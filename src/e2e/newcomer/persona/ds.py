#!/usr/bin/env python3
"""`./ds 'COMMAND'`: the simulated newcomer's only shell, a root shell on their fresh droplet.

Copied into the persona's workspace by persona.py, next to `ds.json` (the SSH target, the README's link
allowlist and the redaction file). Each call runs COMMAND over SSH in a persistent working directory and
exported environment (like one terminal), prints bounded output and appends one line to `ds.log.jsonl`.

The newcomer may read README.md, the files README.md links, any `.toml` spec, `--help` output and anything
outside the repository's `src/`. Reading other source or documents under `src/` is refused and logged as a
violation: the test measures whether the README is enough.
"""

import json
import os
import re
import shlex
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
CONF = json.loads((HERE / "ds.json").read_text())
REPO = "/root/OpenSwarm"
READERS = {"cat", "less", "more", "head", "tail", "sed", "awk", "grep", "egrep", "rg", "view", "vim", "vi",
           "nano", "bat", "xxd", "strings", "od", "nl", "tac", "diff", "cmp",
           "jq", "file"}
LIMIT = 24_000


def secrets():
    try:
        k = Path(CONF["redact_file"]).read_text().strip()
        return [k, k[: len(k) // 2], k[len(k) // 2:]] if k else []
    except OSError:
        return []


def redact(text: str) -> str:
    for s in secrets():
        text = text.replace(s, "<REDACTED>")
    return text


def classify(cmd: str, cwd: str):
    """None if allowed, else the reason this command reads what a newcomer is not given."""
    cd = re.match(r"\s*cd\s+(\S+)\s*(&&|;)", cmd)  # `cd X && cat y` reads X/y
    if cd:
        cwd = os.path.normpath(cd.group(1) if cd.group(1).startswith("/") else os.path.join(cwd, cd.group(1)))
        cmd = cmd[cd.end():]
    try:
        tokens = shlex.split(cmd, comments=False, posix=True)
    except ValueError:
        tokens = cmd.split()
    # `a; b`, `a && b`, `a | b`: shell separators glued to a word are not part of the path
    tokens = [w for t in tokens for w in re.split(r"[;&|]+", t) if w]
    if not any(Path(t).name in READERS for t in tokens):
        return None  # running, listing or passing a path is fine; reading it is not
    recursive = any(re.fullmatch(r"-[a-zA-Z]*[rR][a-zA-Z]*|--recursive", t) for t in tokens) or \
        any(Path(t).name in ("rg", "find") for t in tokens)
    paths = []
    for t in tokens:
        if t.startswith("-") or "://" in t or not re.search(r"[/.]|^src$", t) or Path(t).name in READERS \
                or re.search(r"[=^$()'\"{}<>,]", t) or re.match(r"[sy]/", t):  # expressions, not paths
            continue
        paths.append(os.path.normpath(t if t.startswith("/") else os.path.join(cwd, t)))
    for p in paths:
        if p == REPO and recursive:
            return "recursive search over the repository"
        if p == REPO + "/src" or p.startswith(REPO + "/src/"):
            rel = os.path.relpath(p, REPO)
            if rel in CONF["allowed_docs"] or rel.endswith(".toml") or (os.path.isdir(p) and not recursive):
                continue
            return f"reads {rel}, which README.md does not link"
    if recursive and not paths and (cwd == REPO or cwd.startswith(REPO + "/src")):
        return "recursive search over the repository's source"
    return None


def main() -> int:
    if len(sys.argv) < 2 or sys.argv[1] in ("-h", "--help"):
        print("usage: ./ds 'shell command'   (runs as root on your droplet; cwd and exports persist)")
        return 2
    timeout = 3600.0
    args = sys.argv[1:]
    if args[0] == "--timeout":
        timeout, args = float(args[1]), args[2:]
    cmd = " ".join(args)
    state = HERE / "ds.state.json"
    cwd = json.loads(state.read_text())["cwd"] if state.exists() else REPO
    t0 = time.time()
    entry = {"at": t0, "cwd": cwd, "cmd": redact(cmd)}
    why = classify(cmd, cwd)
    if why:
        entry.update(refused=why, exit=None, seconds=0)
        with open(HERE / "ds.log.jsonl", "a") as f:
            f.write(json.dumps(entry) + "\n")
        print(f"REFUSED by the newcomer harness: {why}. You have README.md, the documents it links, "
              "spec .toml files and --help output.")
        return 126
    script = (f"cd {shlex.quote(cwd)} 2>/dev/null || cd /root\n[ -f /root/.ds_env ] && . /root/.ds_env\n"
              f"{cmd}\n__rc=$?\nexport -p | grep -v ' PWD=\\| OLDPWD=\\| SHLVL=' > /root/.ds_env\n"
              f"printf '\\n__DS_CWD=%s\\n' \"$PWD\"\nexit $__rc\n")
    try:
        p = subprocess.run(CONF["ssh"] + ["bash", "-l", "-s"], input=script.encode(), capture_output=True,
                           timeout=timeout)
        rc, out, err = p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired as e:
        rc, out = 124, (e.stdout or b"").decode(errors="replace")
        err = (e.stderr or b"").decode(errors="replace") + f"\n[ds: timed out after {timeout:.0f} s]"
    m = re.search(r"\n__DS_CWD=(.*)\n?$", out)
    if m:
        out = out[: m.start()]
        state.write_text(json.dumps({"cwd": m.group(1).strip()}))
    out, err = redact(out), redact(err)
    both = out + (("\n[stderr]\n" + err) if err.strip() else "")
    if len(both) > LIMIT:
        both = both[: LIMIT // 3] + f"\n[... {len(both) - LIMIT} bytes cut ...]\n" + both[-2 * LIMIT // 3:]
    print(both, end="" if both.endswith("\n") else "\n")
    print(f"[exit {rc}]")
    entry.update(exit=rc, seconds=round(time.time() - t0, 2), out_tail=both[-1500:])
    with open(HERE / "ds.log.jsonl", "a") as f:
        f.write(json.dumps(entry) + "\n")
    return rc


if __name__ == "__main__":
    sys.exit(main())
