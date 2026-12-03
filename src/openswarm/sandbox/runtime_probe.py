"""Pinned, no-network executable compatibility and teardown fixtures (guest only)."""
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path


def main():
    if os.getuid() != 1000 or os.getgid() != 1000:
        raise SystemExit("fixture must run as guest agent UID")
    mode = sys.argv[1]
    if mode == "compat":
        import fcntl
        import hashlib
        import json
        import sqlite3
        import ssl
        import urllib.request
        child = subprocess.run(["/bin/sh", "-c", "printf shell-ok"], check=True, capture_output=True)
        seen = []
        thread = threading.Thread(target=lambda: seen.append(1))
        thread.start()
        thread.join()
        assert seen == [1] and child.stdout == b"shell-ok"
        db = sqlite3.connect(":memory:")
        assert db.execute("select 1").fetchone() == (1,)
        assert hashlib.sha256(b"compat").hexdigest() and ssl.OPENSSL_VERSION and urllib.request
        with open("/work/runtime.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(lock, fcntl.LOCK_UN)
        Path("/work/notes.txt").write_text("retained episode note\n")
        print(json.dumps({"fixture": "python-compat", "uid": os.getuid(), "python": sys.version.split()[0], "shell": True, "threads": True, "sqlite": True}))
    elif mode == "adversarial":
        for name in ("evil-link", "evil-fifo", "evil-hardlink"):
            try:
                Path("/work", name).unlink()
            except FileNotFoundError:
                pass
        os.symlink("/etc/passwd", "/work/evil-link")
        os.mkfifo("/work/evil-fifo")
        os.link("/work/notes.txt", "/work/evil-hardlink")
        if os.fork() == 0:
            os.setsid()
            if os.fork() == 0:
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
                while True:
                    time.sleep(1)
            os._exit(0)
        print("left detached descendant and hostile file types", flush=True)
    elif mode == "deadline":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if os.fork() == 0:
            os.setsid()
        while True:
            time.sleep(1)
    elif mode == "output-limit":
        while True:
            os.write(1, b"x" * 1024)
            os.write(2, b"\xff" * 1024)
    else:
        raise SystemExit("unknown pinned fixture mode")


if __name__ == "__main__":
    main()
