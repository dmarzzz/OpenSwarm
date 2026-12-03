"""Build a separate world fixture image from a verified trusted base, without mounts.

Run on the isolated Linux worker after its current live run releases the fence.
This never overwrites an existing image or stages any user bundle in the image.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

from openswarm.sandbox.build_adapter_image import copy_ingredient, image_destination


def digest(path):
    with Path(path).open('rb') as source:
        return hashlib.file_digest(source, 'sha256').hexdigest()


def build(manifest_path, package_source, output):
    if sys.platform != 'linux' or os.geteuid() != 0:
        raise RuntimeError('world image build requires the isolated Linux root worker')
    output, package_source = Path(output), Path(package_source).resolve(strict=True)
    if not re.fullmatch('/opt/openswarm/world-image-[a-z0-9-]{1,48}', str(output)):
        raise ValueError('world image output must be a new isolated world-image directory')
    manifest = json.loads(Path(manifest_path).read_text())
    base = manifest['artifacts']['rootfs']
    base_image = Path(base['path'])
    if digest(base_image) != base['sha256']:
        raise ValueError('trusted base image digest differs')
    if shutil.disk_usage(output.parent).free < base_image.stat().st_size * 3 + (128 << 20):
        raise RuntimeError('world image build lacks bounded disk headroom')
    output.mkdir(mode=0o700)
    root = output / 'root'
    root.mkdir(mode=0o755)
    subprocess.run(['debugfs', '-R', f'rdump / {root}', str(base_image)], check=True,
                   capture_output=True, timeout=120)
    if not (root / 'sbin/swarm-init').is_file() or not (root / 'usr/bin/python3').is_file():
        raise RuntimeError('trusted base image extraction is incomplete')
    sources = {}

    def copy(relative, destination):
        source = package_source / relative
        if source.is_symlink() or not source.is_file():
            raise ValueError('image ingredient must be pinned regular source')
        copy_ingredient(source, destination, output)
        sources[relative] = digest(source)

    for name in ('runtime_init.c', 'confinement_probe_init.c', 'guest_network.h',
                 'guest_network_probe.h', 'guest_snapshot.h', 'world_control.h'):
        copy('sandbox/' + name, output / 'build' / name)
    for name in ('__init__.py', 'bundle.py', 'protocol.py', 'worker.py'):
        copy('guestworld/' + name, root / 'opt/openswarm/openswarm/guestworld' / name)
    copy('__init__.py', root / 'opt/openswarm/openswarm/__init__.py')
    for source in sorted((package_source / 'worlds').glob('*.py')):
        copy('worlds/' + source.name, root / 'opt/openswarm/openswarm/worlds' / source.name)
    copy('sandbox/world_worker.py', root / 'opt/openswarm/world_worker.py')
    image_destination(root / 'sbin/swarm-init', output)
    subprocess.run(['gcc', '-static', '-Os', '-Wall', '-Wextra', '-Werror',
                    str(output / 'build/runtime_init.c'), '-o', str(root / 'sbin/swarm-init')],
                   check=True, capture_output=True, timeout=60)
    (root / 'sbin/swarm-init').chmod(0o555)
    image = output / 'world.ext4'
    with image.open('xb') as handle:
        handle.truncate(base_image.stat().st_size)
    subprocess.run(['mkfs.ext4', '-q', '-F', '-d', str(root), str(image)], check=True,
                   capture_output=True, timeout=120)
    image.chmod(0o444)
    result = {**manifest, 'scope': 'guest-world fixture; live isolation/replay proof is separate',
              'world_build': {'base_rootfs': base, 'sources_sha256': sources,
                              'build_script_sha256': digest(__file__)},
              'artifacts': {**manifest['artifacts'], 'rootfs': {'path': str(image), 'sha256': digest(image)}}}
    (output / 'manifest.json').write_text(json.dumps(result, indent=2, sort_keys=True) + '\n')
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--manifest', type=Path, required=True)
    parser.add_argument('--package-source', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    build(args.manifest, args.package_source, args.output)


if __name__ == '__main__':
    main()
