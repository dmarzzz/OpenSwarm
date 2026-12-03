"""Retired LiteLLM launcher; identity helpers remain a security reference.

The pinned upstream proxy calculates token costs in its response/logging path.
New deployments must use the Rust gateway. Existing key cleanup is available
separately through ProxyControl and native_revoke.py.
"""

import grp
import os
from pathlib import Path
import pwd
import subprocess


def run(*args, env=None, **kwargs):
    subprocess.run(args, check=True, env=env, **kwargs)


def locked_password(name):
    # Only inspect the lock marker; never include a password field in evidence.
    with Path('/etc/shadow').open() as source:
        for line in source:
            account, password, *_ = line.rstrip('\n').split(':')
            if account == name:
                return password.startswith(('!', '*'))
    return False


def account_identity(name, uid):
    """Reject collisions or permissive existing accounts before starting units."""
    entry = pwd.getpwnam(name)
    group = grp.getgrnam(name)
    if (entry.pw_uid != uid or entry.pw_gid != uid or group.gr_gid != uid
            or pwd.getpwuid(uid).pw_name != name or grp.getgrgid(uid).gr_name != name
            or entry.pw_dir != '/nonexistent' or entry.pw_shell != '/usr/sbin/nologin'
            or set(os.getgrouplist(name, uid)) != {uid} or group.gr_mem
            or not locked_password(name)):
        raise RuntimeError(f'{name} fixed service identity mismatch')
    return {'name': name, 'uid': uid, 'gid': uid, 'supplementary_groups': [],
            'locked': True, 'shell': '/usr/sbin/nologin', 'home': '/nonexistent'}


def user(name, uid):
    try:
        pwd.getpwnam(name)
    except KeyError:
        try:
            pwd.getpwuid(uid)
        except KeyError:
            pass
        else:
            raise RuntimeError(f'UID {uid} already belongs to another user')
        try:
            group = grp.getgrnam(name)
        except KeyError:
            try:
                grp.getgrgid(uid)
            except KeyError:
                run('groupadd', '--system', '--gid', str(uid), name)
            else:
                raise RuntimeError(f'GID {uid} already belongs to another group')
        else:
            if group.gr_gid != uid or group.gr_mem:
                raise RuntimeError(f'{name} group identity mismatch')
        run('useradd', '--system', '--uid', str(uid), '--gid', str(uid),
            '--no-create-home', '--home-dir', '/nonexistent',
            '--shell', '/usr/sbin/nologin', name)
    return account_identity(name, uid)



def main():
    """Refuse before reading host configuration or performing provisioning."""
    raise SystemExit(
        'legacy LiteLLM runtime retired: upstream calculates token costs; use Rust gateway'
    )


if __name__ == '__main__':
    main()
