"""Benign real process tree for the local guardian's fault exercises."""

import fcntl
import os
from pathlib import Path
import signal
import subprocess
import sys
import time


if __name__ == "__main__":
    path, depth, mode = Path(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    stopping = False

    def stop(*_):
        global stopping
        stopping = True

    signal.signal(signal.SIGTERM, stop)
    with path.open("a") as output:
        fcntl.flock(output, fcntl.LOCK_EX)
        output.write(f"{depth} {os.getpid()}\n")
        output.flush()
        os.fsync(output.fileno())
    child = (subprocess.Popen([sys.executable, __file__, str(path), str(depth - 1), mode])
             if depth else None)
    start = time.monotonic()
    while not stopping and time.monotonic() - start < 30:
        if depth == 2 and len(path.read_text().splitlines()) == 3:
            if mode in ("stdout", "stderr", "both"):
                if mode in ("stdout", "both"):
                    os.write(1, b"o" * 4096)
                if mode in ("stderr", "both"):
                    os.write(2, b"e" * 4096)
            elif mode in ("ok", "fail"):
                os.write(1, b"fixture stdout\n")
                os.write(2, b"fixture stderr\n")
                break
        time.sleep(0.005)
    if child:
        child.terminate()
        child.wait(timeout=2)
    sys.exit(7 if depth == 2 and mode == "fail" else 0)
