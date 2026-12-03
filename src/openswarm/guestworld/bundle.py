"""Content-addressed world source as canonical JSON, without archive extraction."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import stat

SCHEMA = 'openswarm.world-bundle.v1'
MAX_BUNDLE = 512 << 10
MAX_FILE = 64 << 10
MAX_FILES = 32
NAME = re.compile(r'[a-z][a-z0-9-]{2,39}\Z')
FILE = re.compile(r'[a-zA-Z_][a-zA-Z_0-9]{0,47}\.py\Z')
ENTRY = re.compile(r'([a-zA-Z_][a-zA-Z_0-9]{0,47}):([a-zA-Z_][a-zA-Z_0-9]{0,47})\Z')


def canonical(value):
    return json.dumps(value, allow_nan=False, sort_keys=True, separators=(',', ':'),
                      ensure_ascii=True).encode('ascii')


def decode(raw, *, maximum=MAX_BUNDLE):
    if type(raw) is not bytes or not raw or len(raw) > maximum:
        raise ValueError('world JSON exceeds its byte bound')

    def object_pairs(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError('duplicate world JSON field')
            result[key] = value
        return result

    def invalid(value):
        raise ValueError('nonfinite world JSON value')

    try:
        value = json.loads(raw, object_pairs_hook=object_pairs, parse_constant=invalid)
        # Includes float overflow (1e999), noncanonical input, and duplicate keys.
        if canonical(value) != raw:
            raise ValueError('world JSON must be canonical')
        pending, nodes = [(value, 0)], 0
        while pending:
            item, depth = pending.pop()
            nodes += 1
            if depth > 32 or nodes > 100000:
                raise ValueError('world JSON structure exceeds its bound')
            if type(item) is dict:
                pending.extend((v, depth + 1) for v in item.values())
            elif type(item) is list:
                pending.extend((v, depth + 1) for v in item)
            elif type(item) is int and abs(item) > 2**63 - 1:
                raise ValueError('world integer exceeds signed 64 bits')
        return value
    except (RecursionError, UnicodeError) as error:
        raise ValueError('invalid bounded world JSON') from error


def validate(raw, *, expected_sha256=None):
    value = decode(raw)
    digest = hashlib.sha256(raw).hexdigest()
    if expected_sha256 is not None and digest != expected_sha256:
        raise ValueError('world bundle digest differs')
    if type(value) is not dict or set(value) != {'schema', 'manifest', 'files'} or value['schema'] != SCHEMA:
        raise ValueError('unknown world bundle schema')
    manifest, files = value['manifest'], value['files']
    if type(manifest) is not dict or set(manifest) != {'name', 'entry', 'api'} or manifest['api'] != 1 \
            or type(manifest['api']) is not int or type(manifest['name']) is not str \
            or not NAME.fullmatch(manifest['name']) or type(manifest['entry']) is not str:
        raise ValueError('invalid world manifest')
    entry = ENTRY.fullmatch(manifest['entry'])
    if not entry or type(files) is not dict or not 1 <= len(files) <= MAX_FILES:
        raise ValueError('invalid world entry or file count')
    for name, source in files.items():
        if not FILE.fullmatch(name) or type(source) is not str or len(source.encode('utf-8')) > MAX_FILE \
                or '\x00' in source:
            raise ValueError('world files must be bounded, flat Python source files')
    if entry[1] + '.py' not in files:
        raise ValueError('world entry file is absent')
    return {'sha256': digest, 'bytes': len(raw), 'manifest': manifest, 'files': files}


def pack(directory: Path, manifest: dict):
    """Read plain files through an owned directory fd; never execute Python."""
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    files = {}
    try:
        names = sorted(os.listdir(fd))
        if not 1 <= len(names) <= MAX_FILES:
            raise ValueError('world directory file count exceeds its bound')
        for name in names:
            if not FILE.fullmatch(name):
                raise ValueError('world directory contains unsupported path')
            child = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
            info = os.fstat(child)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > MAX_FILE:
                os.close(child)
                raise ValueError('world source is not one bounded regular file')
            with os.fdopen(child, 'rb') as stream:
                raw = stream.read(MAX_FILE + 1)
                if len(raw) != info.st_size:
                    raise ValueError('world source changed while packing')
            files[name] = raw.decode('utf-8')
    finally:
        os.close(fd)
    raw = canonical({'schema': SCHEMA, 'manifest': manifest, 'files': files})
    validate(raw)
    return raw
