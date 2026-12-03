"""Run targets for `openswarm run --on TARGET` (WORLD_UX.md "Targets", slice 5).

A target is `local` (this Linux/KVM machine, as root), `ssh://root@HOST` (a host you bring, its key already in
`~/.ssh/known_hosts`), or a plugin: an executable `openswarm-target-NAME` named in the user's allowlist,
`$OPENSWARM_CONFIG_DIR/targets.toml` (default `~/.config/openswarm/targets.toml`), never found on `PATH`. A
project's `openswarm.targets.toml` is only a suggestion: it is shown, never executed, until the user copies it.

    [targets.do]
    path = "/home/me/deploy/scripts/openswarm-target-do"
    pass_env = ["DIGITALOCEAN_TOKEN"]      # optional: the plugin's own credential, by name

The protocol is one JSON request on stdin and one JSON reply on stdout (`openswarm.target/1`):
`plan`, `up`, `down`, `status`, `list`. The trust boundary:

- The plugin runs with a scrubbed environment (PATH, HOME, USER, LANG, TMPDIR and its `pass_env` names, never a
  provider-key or OpenSwarm variable), no inherited descriptors and an empty temporary working directory. It is
  never sent the provider key, the root identity's private half or any local path: `up` carries the root
  identity's public key, which the plugin installs for root on the host it creates. This is not a sandbox: the
  plugin runs as you, and the allowlist is the boundary.
- `up` returns the host's address and SSH host key. OpenSwarm writes that key into the target's own
  `known_hosts` before its first connection (trust on first use) and records its fingerprint; every later SSH
  connection checks that pinned key strictly.
- `down` returns a readback, which is recorded as the plugin's claim. OpenSwarm then re-probes the address itself:
  the host counts as gone only when nothing accepts on its SSH port at every attempt, or when a different host
  key answers there (the address was reused). A host that still answers with the pinned key, or that accepts but shows no key, is
  reported as still up whatever the plugin said.
- Every lease has a TTL the plugin enforces; OpenSwarm records the expiry and refuses to start a run on a lease
  without enough time left.
"""
from __future__ import annotations

import json
import math
import os
import re
import socket
import stat
import subprocess
import time
from pathlib import Path

from .core import Refusal

PROTOCOL = "openswarm.target/1"
NAME = re.compile(r"^[a-z][a-z0-9-]{0,30}$")
ENV_NAME = re.compile(r"^[A-Z_][A-Z0-9_]{0,63}$")
# Names a plugin may never receive, even when a config asks: model-provider keys and OpenSwarm's own settings.
FORBIDDEN_ENV = re.compile(r"^(OPENSWARM_.*|OPENAI_.*|ANTHROPIC_.*|.*_API_KEY|SSH_AUTH_SOCK|SSH_AGENT_PID)$")
BASE_ENV = ("PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TMPDIR")
KEY_TYPES = ("ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "ssh-rsa")
TIMEOUTS = {"plan": 120, "up": 3600, "down": 1800, "status": 120, "list": 120}
REPLY_LIMIT = 1 << 20


def config_dir() -> Path:
    return Path(os.environ.get("OPENSWARM_CONFIG_DIR") or Path.home() / ".config" / "openswarm")


def parse_target(text: str) -> dict:
    """`local`, `ssh://root@host` or an allowlisted plugin name."""
    if text == "local":
        return {"kind": "local", "name": "local"}
    if text.startswith("ssh://"):
        user, sep, host = text[len("ssh://"):].rstrip("/").partition("@")
        if not sep or user != "root":
            raise Refusal("bad-input", f"--on {text}: name root, as ssh://root@HOST (registration runs as root)")
        if not re.fullmatch(r"[A-Za-z0-9.-]{1,253}|\[[0-9A-Fa-f:]{2,45}\]", host):
            raise Refusal("bad-input", f"--on {text}: HOST is a name or an address (port 22)")
        return {"kind": "ssh", "name": "ssh-" + re.sub(r"[^a-z0-9-]", "-", host.lower().strip("[]"))[:40],
                "host": host.strip("[]")}
    if NAME.match(text):
        return {"kind": "plugin", "name": text}
    raise Refusal("bad-input", f"--on {text}: a target is `local`, `ssh://root@HOST` or an allowlisted plugin name")


# --------------------------------------------------------------------------------------------- allowlist


def _toml_targets(text: str, source: Path) -> dict:
    """The `[targets.NAME]` tables of a small TOML file: `path = "..."` and `pass_env = ["A", ...]` only."""
    out, current = {}, None
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.split("#", 1)[0].strip() if not raw.strip().startswith("path") else raw.strip()
        if not line or line.startswith("#"):
            continue
        header = re.fullmatch(r"\[targets\.([a-z][a-z0-9-]{0,30})\]", line)
        if header:
            if header.group(1) in out:
                raise Refusal("bad-config", f"{source}:{number}: [targets.{header.group(1)}] appears twice")
            current = out.setdefault(header.group(1), {})
            continue
        if line.startswith("["):
            raise Refusal("bad-config", f"{source}:{number}: only [targets.NAME] tables are read here")
        key, sep, value = (part.strip() for part in line.partition("="))
        if not sep or current is None:
            raise Refusal("bad-config", f"{source}:{number}: expected `key = value` inside [targets.NAME]")
        if key == "path":
            match = re.fullmatch(r'"([^"\\]{1,4096})"\s*(#.*)?', value)
            if not match:
                raise Refusal("bad-config", f"{source}:{number}: path is one double-quoted string")
            current["path"] = match.group(1)
        elif key == "pass_env":
            names = re.findall(r'"([^"]*)"', value)
            if not re.fullmatch(r'\[\s*("[^"]*"\s*,?\s*)*\]', value):
                raise Refusal("bad-config", f"{source}:{number}: pass_env is a list of quoted names")
            current["pass_env"] = names
        else:
            raise Refusal("bad-config", f"{source}:{number}: unknown key {key!r} (path, pass_env)")
    return out


def allowlist() -> dict:
    """Every allowlisted plugin: the user's config only (a project's file is untrusted input)."""
    path = config_dir() / "targets.toml"
    if not path.is_file():
        return {}
    return {name: dict(entry, source=str(path), origin="user")
            for name, entry in _toml_targets(path.read_text(), path).items()}


def suggestion(name: str, project: Path | None) -> str:
    """A project's `openswarm.targets.toml` entry, shown for the user to copy; never executed."""
    if project is None or not (project / "openswarm.targets.toml").is_file():
        return ""
    try:
        entry = _toml_targets((project / "openswarm.targets.toml").read_text(), project).get(name)
    except Refusal:
        return ""
    if not entry or not entry.get("path"):
        return ""
    return (f"\n  this project suggests [targets.{name}] path = \"{entry['path']}\". Project files are not trusted to "
            "name executables: read that plugin, and copy the entry yourself if you trust it.")


def _unsafe_mode(path: Path) -> str | None:
    st = path.stat()
    if st.st_uid not in (0, os.getuid()):
        return f"{path} is owned by uid {st.st_uid}, not you or root"
    if st.st_mode & (stat.S_IWGRP | stat.S_IWOTH):
        return f"{path} is writable by group or others"
    return None


def resolve_plugin(name: str, project: Path | None) -> dict:
    """The allowlisted executable for `name`, checked; refuses anything not named in config."""
    entry = allowlist().get(name)
    if entry is None:
        where = config_dir() / "targets.toml"
        raise Refusal("target-not-allowed",
                      f"--on {name}: no plugin named {name!r} is allowlisted. Plugins are never found on PATH.\n"
                      f"  fix: add it to {where}:\n"
                      f"    [targets.{name}]\n    path = \"/absolute/path/to/openswarm-target-{name}\""
                      + suggestion(name, project))
    raw = entry.get("path")
    if not raw:
        raise Refusal("bad-config", f"{entry['source']}: [targets.{name}] has no path")
    path = Path(raw).expanduser()
    if not path.is_absolute():
        raise Refusal("bad-config", f"{entry['source']}: [targets.{name}] path must be absolute")
    if path.name != f"openswarm-target-{name}":
        raise Refusal("bad-config", f"{entry['source']}: [targets.{name}] must name an executable called "
                      f"openswarm-target-{name}, not {path.name}")
    real = path.resolve()
    if not real.is_file() or not os.access(real, os.X_OK):
        raise Refusal("target-not-allowed", f"{path} is not an executable file")
    for candidate in (real, *real.parents):  # nobody else may swap the file or any directory above it
        problem = _unsafe_mode(candidate)
        if problem and not (candidate.stat().st_mode & stat.S_ISVTX and candidate != real.parent):
            raise Refusal("target-not-allowed", f"plugin {name}: {problem}")
    passed = entry.get("pass_env", [])
    for var in passed:
        if not ENV_NAME.match(var) or FORBIDDEN_ENV.match(var):
            raise Refusal("bad-config", f"{entry['source']}: plugin {name} may not receive {var!r} "
                          "(provider keys and OpenSwarm settings never reach a plugin)")
    return {"name": name, "path": str(real), "pass_env": passed, "source": entry["source"],
            "origin": entry["origin"]}


# --------------------------------------------------------------------------------------------- protocol


def plugin_env(plugin: dict, environ=os.environ) -> dict:
    env = {k: environ[k] for k in BASE_ENV if k in environ}
    for var in plugin["pass_env"]:
        if var in environ:
            env[var] = environ[var]
    return env


def last_object(text: str):
    for line in reversed(text.strip().splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                value = json.loads(line)
            except ValueError:
                continue
            if isinstance(value, dict):
                return value
    try:
        value = json.loads(text)
        return value if isinstance(value, dict) else None
    except ValueError:
        return None


def call(plugin: dict, op: str, state_dir: Path, request: dict, runner=subprocess.run, environ=os.environ) -> dict:
    """One protocol exchange. stderr goes to `<state>/plugin.log`; the reply must say ok."""
    if op not in TIMEOUTS:
        raise ValueError(op)
    import tempfile
    state_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    body = dict(request, protocol=PROTOCOL, op=op)
    log = state_dir / "plugin.log"
    with open(log, "ab") as err, tempfile.TemporaryDirectory(prefix="openswarm-target-") as cwd:
        err.write(f"\n--- {time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} {op}\n".encode())
        err.flush()
        try:  # an empty working directory: the state beside the log (root keys) is not the plugin's
            proc = runner([plugin["path"]], input=json.dumps(body).encode(), stdout=subprocess.PIPE, stderr=err,
                          env=plugin_env(plugin, environ), cwd=cwd, close_fds=True, timeout=TIMEOUTS[op])
        except subprocess.TimeoutExpired:
            raise Refusal("target-failed", f"plugin {plugin['name']} {op} gave no answer in {TIMEOUTS[op]} s "
                          f"(log: {log})") from None
    out = (proc.stdout or b"")[:REPLY_LIMIT].decode(errors="replace")
    reply = last_object(out)
    if proc.returncode != 0 or not reply or reply.get("ok") is not True:
        detail = (reply or {}).get("error") or (reply or {}).get("message") or f"exit {proc.returncode}"
        raise Refusal("target-failed", f"plugin {plugin['name']} {op}: {str(detail)[:600]} (log: {log})")
    return reply


def check_up_reply(reply: dict, ttl_s: int, now: float | None = None) -> dict:
    """The fields OpenSwarm takes from `up`, validated: address, port, host key, expiry within the asked TTL."""
    host = reply.get("host")
    if not isinstance(host, str) or not re.fullmatch(r"(?!-)[A-Za-z0-9.:-]{1,253}", host):
        raise Refusal("target-failed", "plugin up: `host` must be an address or name")
    port = reply.get("port", 22)
    if type(port) is not int or not 0 < port < 65536:
        raise Refusal("target-failed", "plugin up: `port` must be an integer port")
    key = reply.get("host_key")
    parts = key.split() if isinstance(key, str) else []
    if len(parts) < 2 or parts[0] not in KEY_TYPES or not re.fullmatch(r"[A-Za-z0-9+/]+={0,2}", parts[1]):
        raise Refusal("target-failed", "plugin up: `host_key` must be an SSH public host key (type and base64)")
    expires = reply.get("expires_at")
    now = time.time() if now is None else now
    if (type(expires) not in (int, float) or not math.isfinite(expires)
            or not now < expires <= now + ttl_s + 600):
        raise Refusal("target-failed", "plugin up: `expires_at` (unix seconds) must fall within the TTL asked for")
    return {"host": host, "port": port, "host_key": f"{parts[0]} {parts[1]}", "expires_at": float(expires)}


def known_hosts_line(host: str, port: int, key: str) -> str:
    return f"{host if port == 22 else f'[{host}]:{port}'} {key}\n"


def fingerprint(key: str) -> str:
    proc = subprocess.run(["ssh-keygen", "-lf", "-"], input=key.encode(), capture_output=True)
    if proc.returncode != 0:
        raise Refusal("target-failed", "the host key the plugin returned does not parse")
    return proc.stdout.decode().split()[1]


# --------------------------------------------------------------------------------------------- re-probe


def scan_keys(host: str, port: int, timeout: int = 5) -> list:
    try:
        proc = subprocess.run(["ssh-keyscan", "-T", str(timeout), "-p", str(port), host], capture_output=True,
                              timeout=timeout * 4)
    except subprocess.TimeoutExpired:
        return []
    keys = []
    for line in proc.stdout.decode(errors="replace").splitlines():
        parts = line.split()
        if len(parts) >= 3 and not line.startswith("#"):
            keys.append(f"{parts[1]} {parts[2]}")
    return keys


def tcp_open(host: str, port: int, timeout: float = 5.0) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def reprobe(host: str, port: int, pinned_key: str, attempts: int = 3, pause: float = 10.0, sleep=time.sleep,
            connect=tcp_open, scan=scan_keys) -> dict:
    """OpenSwarm's own check that a host is gone, independent of the plugin's readback: gone when a different host
    key answers (the address was reused), or when nothing accepts on the SSH port at every one of `attempts`
    probes (one dropped packet is not proof). Anything that still accepts keeps it "not gone"."""
    observations = []
    for attempt in range(1, attempts + 1):
        if connect(host, port):
            keys = scan(host, port)
            if keys and pinned_key not in keys:
                observations.append("a different host key answers")
                return {"gone": True, "reason": "a different host key answers (the address was reused)",
                        "attempts": attempt, "observations": observations}
            observations.append("still answers with the pinned key" if keys else "accepts, but shows no SSH key")
        else:
            observations.append("no answer on the SSH port")
        if attempt < attempts:
            sleep(pause)
    gone = all(o == "no answer on the SSH port" for o in observations)
    return {"gone": gone, "reason": "nothing accepts on the SSH port" if gone else
            next(o for o in observations if o != "no answer on the SSH port"),
            "attempts": attempts, "observations": observations}
