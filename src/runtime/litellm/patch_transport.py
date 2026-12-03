"""Disable LiteLLM 1.105.0's unaccounted, unconditional model POST retry.

Apply to the installed locked wheel during provisioning, before starting proxy
workers. No request-time monkey patch, new retry, or exception translation.
Upstream: litellm/llms/custom_httpx/http_handler.py in PyPI litellm==1.105.0.
"""

import argparse
import ast
import hashlib
from importlib import metadata
import json
import os
from pathlib import Path
import stat
import tempfile

PATCH_ID = 'openswarm-litellm-1.105.0-post-once-v1'
VERSION = '1.105.0'
RELATIVE = Path('litellm/llms/custom_httpx/http_handler.py')
BEFORE_SHA256 = 'd0ef6e29286e113def96af89568b57805e199a3c1224af08609af195c024b592'
AFTER_SHA256 = 'fd92ae0d2026811ec1a34bcd6f9c73807204613cf51d738b06621360a1a03723'
RETRY = '''        except (httpx.RemoteProtocolError, httpx.ConnectError):
            # Retry the request with a new session if there is a connection error
            new_client: Final = self.create_client(timeout=timeout, event_hooks=self.event_hooks)
            try:
                return await self.single_connection_post_request(
                    url=url,
                    client=new_client,
                    data=data,
                    json=json,
                    params=params,
                    headers=headers,
                    stream=stream,
                    content=content,
                )
            finally:
                await new_client.aclose()
'''
RAISE = '''        except (httpx.RemoteProtocolError, httpx.ConnectError):
            # OpenSwarm: one accounted attempt must never silently redispatch a POST.
            raise
'''


def digest(data):
    return hashlib.sha256(data).hexdigest()


def patched_bytes(data, version):
    if version != VERSION:
        raise ValueError('unsupported LiteLLM version')
    actual = digest(data)
    if actual == AFTER_SHA256:
        return data
    if actual != BEFORE_SHA256:
        raise ValueError('unexpected LiteLLM transport source hash')
    source = data.decode('utf-8')
    tree = ast.parse(source)
    handler = next(node for node in tree.body
                   if isinstance(node, ast.ClassDef) and node.name == 'AsyncHTTPHandler')
    method = next(node for node in handler.body
                  if isinstance(node, ast.AsyncFunctionDef) and node.name == 'post')
    lines = source.splitlines(keepends=True)
    body = ''.join(lines[method.lineno - 1:method.end_lineno])
    if body.count(RETRY) != 1:
        raise ValueError('expected POST retry branch missing')
    lines[method.lineno - 1:method.end_lineno] = [body.replace(RETRY, RAISE, 1)]
    result = ''.join(lines).encode('utf-8')
    if digest(result) != AFTER_SHA256:
        raise ValueError('patched transport source hash mismatch')
    return result


def install(path, version, *, check=False):
    path = Path(path)
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise ValueError('transport must be an ordinary, unlinked regular file')
    data = path.read_bytes()
    result = patched_bytes(data, version)
    if check and data != result:
        raise ValueError('transport patch is not installed')
    if data != result:
        descriptor, name = tempfile.mkstemp(prefix='.transport-patch-', dir=path.parent)
        try:
            with os.fdopen(descriptor, 'wb') as output:
                os.fchmod(output.fileno(), stat.S_IMODE(info.st_mode))
                output.write(result)
                output.flush()
                os.fsync(output.fileno())
            os.replace(name, path)
            parent = os.open(path.parent, os.O_RDONLY)
            try:
                os.fsync(parent)
            finally:
                os.close(parent)
        finally:
            Path(name).unlink(missing_ok=True)
    if digest(path.read_bytes()) != AFTER_SHA256:
        raise ValueError('transport patch readback failed')
    return {'patch_id': PATCH_ID, 'version': VERSION,
            'before_sha256': BEFORE_SHA256, 'after_sha256': AFTER_SHA256,
            'installed_sha256': AFTER_SHA256}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args()
    distribution = metadata.distribution('litellm')
    result = install(distribution.locate_file(RELATIVE), distribution.version, check=args.check)
    print(json.dumps(result, sort_keys=True))


if __name__ == '__main__':
    main()
