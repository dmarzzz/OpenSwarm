"""Pinned guest launcher; staged at /opt/openswarm/world_worker.py."""
import sys

sys.path.insert(0, '/opt/openswarm')
from openswarm.guestworld.worker import main  # noqa: E402

if __name__ == '__main__':
    main()
