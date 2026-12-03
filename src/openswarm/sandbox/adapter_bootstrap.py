"""Image-pinned helper; configuration writes and CLI exec occur as guest UID1000."""
import json
import os
from pathlib import Path
import stat
import sys

PROGRAMS = {"codex": "/usr/local/bin/codex", "pi": "/opt/openswarm/agents/pi/pi",
            "claude": "/usr/local/bin/claude"}
BASE_ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/work", "CODEX_HOME": "/work/.codex",
            "LANG": "C.UTF-8", "TERM": "dumb", "TMPDIR": "/work/tmp"}


def codex_home():
    directory = Path("/work/.codex")
    directory.mkdir(mode=0o700, exist_ok=True)
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 1000:
        raise ValueError("Codex home must be a guest-owned directory")


def main():
    if os.getuid() != 1000 or os.getgid() != 1000:
        raise RuntimeError("adapter bootstrap must run as guest agent UID1000")
    if len(sys.argv) == 3 and sys.argv[1] == "--probe":
        kind, _, operation = sys.argv[2].partition("-")
        if kind not in PROGRAMS or operation not in {"version", "help"}:
            raise ValueError("unknown fixed adapter probe")
        if kind == "codex":
            codex_home()
        environment = {**BASE_ENV, "PI_PACKAGE_DIR": "/opt/openswarm/agents/pi", "PI_OFFLINE": "1",
                       "PI_CODING_AGENT_DIR": "/work/.pi/agent",
                       "DISABLE_UPDATES": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"}
        os.execve(PROGRAMS[kind], [PROGRAMS[kind], "--" + operation], environment)
    raw = "".join(sys.argv[1:])
    if not raw or len(raw) > 48 << 10:
        raise ValueError("adapter payload exceeds bound")
    value = json.loads(raw)
    if set(value) != {"adapter", "argv", "env", "files"} or value["adapter"] not in {"codex", "pi"} \
            or value["argv"][0] != PROGRAMS[value["adapter"]]:
        raise ValueError("invalid fixed adapter capsule")
    if value["adapter"] == "codex":
        codex_home()
    for item in value["files"]:
        path = Path(item["path"])
        allowed = {"codex": {"/work/.codex/models.json"}, "pi": {
            "/work/.pi/agent/models.json", "/work/.pi/agent/settings.json", "/work/.pi/agent/mcp.json"}}
        if str(path) not in allowed[value["adapter"]]:
            raise ValueError("adapter configuration path is not fixed")
        directories = (Path("/work/.pi"), path.parent) if value["adapter"] == "pi" else (path.parent,)
        for directory in directories:
            directory.mkdir(mode=0o700, exist_ok=True)
            info = directory.lstat()
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != 1000:
                raise ValueError("adapter configuration parent is not a guest-owned directory")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_NONBLOCK | os.O_NOFOLLOW, 0o600)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != 1000:
                raise ValueError("adapter configuration is not a private regular file")
            os.fchmod(fd, 0o600)
            os.ftruncate(fd, 0)
            with os.fdopen(fd, "w", closefd=False) as stream:
                stream.write(item["content"])
        finally:
            os.close(fd)
    # This fresh environment contains only recipe literals, including a dummy
    # credential. It never inherits the host or previous guest environment.
    os.execve(value["argv"][0], value["argv"], {**BASE_ENV, **value["env"]})


if __name__ == "__main__":
    main()
