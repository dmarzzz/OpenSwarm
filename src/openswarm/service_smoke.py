"""Linux-root proof of world/edge/admin Unix-UID separation, without guests.

Uses only explicitly provisioned openswarm service accounts/directories. Each
child receives its UID/GID from Popen and no supplementary groups. A trusted
child wrapper applies no_new_privs before importing its service implementation.
"""
from __future__ import annotations

import argparse
import asyncio
import ctypes
import hashlib
import json
import os
from pathlib import Path
import platform
import pwd
import select
import signal
import stat
import subprocess
import sys
import time
import uuid

import aiohttp

from .journal import encode
from .replay import _decode, check
from .services import PROTOCOL, WorldRemote
from .sequencer import RunClosed

UIDS = {"world": 65010, "edge": 65011, "scorer": 65014, "runner": 65015}
STATUS_FIELDS = ("Uid", "Gid", "Groups", "CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb",
                 "NoNewPrivs", "Seccomp")


def process_status(pid):
    raw = Path(f"/proc/{pid}/status").read_text()
    return {key: value.strip() for line in raw.splitlines() if ":" in line
            for key, value in [line.split(":", 1)] if key in STATUS_FIELDS}


def verify_process_status(status, uid):
    if any([int(x) for x in status[key].split()] != [uid] * 4 for key in ("Uid", "Gid")):
        raise RuntimeError("service UID/GID readback differs")
    if status["Groups"] or status["NoNewPrivs"] != "1":
        raise RuntimeError("service has extra groups or permits privilege gain")
    if any(int(status[key], 16) for key in ("CapInh", "CapPrm", "CapEff", "CapAmb")):
        raise RuntimeError("service retained an active capability")
    return status


def _child_ready(role):
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(38, 1, 0, 0, 0) != 0:  # PR_SET_NO_NEW_PRIVS, inherited by exec.
        raise OSError(ctypes.get_errno(), "cannot apply service no_new_privs")
    print(encode({"kind": "service-probe-ready", "role": role, "pid": os.getpid()}).decode(),
          end="", flush=True)


def _spec():
    raw = sys.stdin.buffer.readline(16385)
    if not raw.endswith(b"\n") or len(raw) > 16384:
        raise ValueError("invalid service probe instruction")
    return _decode(raw.decode())


async def _client(spec):
    remote = WorldRemote(Path(spec["socket"]), server_uid=UIDS["world"], agents=["box/a", "box/b"])
    operation = spec["operation"]
    if operation == "open":
        await remote.open()
        return {"ok": True, "health": await remote.health()}
    if operation == "finish":
        return {"ok": True, "final": await remote.finish("distinct UID proof completed")}
    if operation == "scoped":
        allowed = {"view": await remote.view("box/a"), "rules": await remote.rules(),
                   "describe": await remote.describe(), "messages": await remote.messages("box/a")}
        denied = []
        for name, call in (("other-agent-view", lambda: remote.view("box/b")),
                           ("other-agent-act", lambda: remote.act("box/b", {"a": "order", "price": 30})),
                           ("admin-open", remote.open), ("admin-tick", remote.tick),
                           ("admin-finish", remote.finish)):
            try:
                await call()
            except PermissionError:
                denied.append(name)
            else:
                raise AssertionError(f"unexpected service capability: {name}")
        try:
            with (Path(spec["run_dir"]) / "arena-inputs.jsonl").open("ab"):
                pass
        except PermissionError:
            denied.append("world-journal-write")
        else:
            raise AssertionError("edge UID could open world journal for writing")
        return {"ok": True, "allowed": allowed, "denied": denied}
    if operation in {"denied", "lost"}:
        try:
            if operation == "denied":
                await remote.health()
            else:
                await remote.act("box/a", {"a": "order", "price": 30})
        except RunClosed as error:
            return {"ok": True, "refusal": type(error).__name__, "message": str(error)}
        raise AssertionError("unavailable/unauthorized world unexpectedly answered")
    raise ValueError("unknown service probe operation")


def child(role):
    _child_ready(role)
    if role == "world":
        from .service_worker import main
        return main()
    if role == "edge":
        from .edge_worker import main
        return main()
    spec = _spec()
    if role == "score":
        result = check(Path(spec["run_dir"]))
        if not result["ok"]:
            raise AssertionError("distinct scorer replay failed")
    else:
        result = asyncio.run(_client(spec))
    print(encode(result).decode(), end="", flush=True)
    return 0


class Child:
    def __init__(self, role, uid, directory):
        self.process = subprocess.Popen(
            [sys.executable, "-m", "openswarm.service_smoke", "--child", role],
            user=uid, group=uid, extra_groups=[], cwd=directory, start_new_session=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={"PATH": "/usr/bin:/bin", "PYTHONPATH": str(Path(__file__).resolve().parents[1]),
                 "PYTHONDONTWRITEBYTECODE": "1", "LANG": "C.UTF-8"},
        )
        self.buffer = b""
        self.stderr = ""
        try:
            ready = self.line()
            if ready != {"kind": "service-probe-ready", "role": role, "pid": self.process.pid}:
                raise RuntimeError("wrong service probe startup")
            self.status = verify_process_status(process_status(self.process.pid), uid)
        except BaseException:
            self.stop()
            raise

    def line(self, timeout=10):
        deadline = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.process.stdout], [], [], remaining)[0]:
                raise TimeoutError("service did not report readiness")
            data = os.read(self.process.stdout.fileno(), 65536)
            if not data:
                raise RuntimeError("service closed its evidence channel")
            self.buffer += data
            if len(self.buffer) > 1 << 20:
                raise RuntimeError("service evidence exceeds its bound")
        line, self.buffer = self.buffer.split(b"\n", 1)
        return _decode(line.decode())

    def send(self, spec):
        self.process.stdin.write(encode(spec))
        self.process.stdin.flush()
        self.process.stdin.close()
        self.process.stdin = None

    def finish(self):
        stdout, stderr = self.process.communicate(timeout=10)
        self.stderr = stderr[:8192].decode("utf-8", errors="replace")
        if (self.process.returncode != 0 or len(stderr) > 8192 or b"Traceback" in stderr
                or self.buffer + stdout):
            raise RuntimeError(f"unexpected service termination (exit {self.process.returncode})")

    def stop(self):
        if self.process.poll() is None:
            os.killpg(self.process.pid, signal.SIGTERM)
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait(timeout=5)
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
            if stream is not None:
                stream.close()


def _directory(base, role, tag):
    uid = UIDS[role]
    account = pwd.getpwnam("openswarm-" + role)
    if (account.pw_uid, account.pw_gid) != (uid, uid):
        raise RuntimeError("service account provisioning differs")
    parent = base / ("openswarm-" + role)
    info = parent.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != uid or info.st_mode & 0o022:
        raise RuntimeError("untrusted service directory")
    path = parent / tag
    path.mkdir(mode=0o755)
    os.chown(path, uid, uid)
    return path


async def prove(base):
    if platform.system() != "Linux" or os.geteuid() != 0:
        raise RuntimeError("service smoke requires Linux root and provisioned service UIDs")
    tag = "sm-" + uuid.uuid4().hex[:8]
    directories = {role: _directory(base, role, tag) for role in UIDS}
    socket_path = directories["world"] / "world.sock"
    run_dir = directories["world"] / "world"
    processes = []
    statuses = {}

    def start(role, identity):
        process = Child(role, UIDS[identity], directories[identity])
        processes.append(process)
        statuses[f"{identity}:{process.process.pid}"] = process.status
        return process

    def client(identity, operation, **extra):
        process = start("client", identity)
        process.send({"socket": str(socket_path), "operation": operation, **extra})
        result = process.line()
        process.finish()
        return result

    try:
        world = start("world", "world")
        world.send({"protocol": PROTOCOL, "socket": str(socket_path), "run_dir": str(run_dir),
                    "world": {"task": "market", "agents": ["box/a", "box/b"], "durationS": 60},
                    "access": [
                        {"uid": UIDS["edge"], "agents": ["box/a"], "administrative": False},
                        {"uid": UIDS["runner"], "agents": ["box/a", "box/b"], "administrative": True}],
                    "metadata": {"runtime": "distinct-uid-service-proof", "guests": False}})
        ready = world.line()
        if ready.get("kind") != "world-service-ready" or ready.get("uid") != UIDS["world"]:
            raise RuntimeError("world failed to start")
        opened = client("runner", "open")
        scoped = client("edge", "scoped", run_dir=str(run_dir))
        unauthorized = client("scorer", "denied")
        edge = start("edge", "edge")
        edge.send({"protocol": "openswarm.edge-worker.v1", "world_socket": str(socket_path),
                   "world_uid": UIDS["world"], "peers": {"127.0.0.1": "box/a"},
                   "listen_host": "127.0.0.1", "port": 0,
                   "evidence_dir": str(directories["edge"] / "evidence"), "models": None})
        ready = edge.line()
        if ready.get("kind") != "edge-service-ready" or ready.get("uid") != UIDS["edge"]:
            raise RuntimeError("edge failed to start")
        url = f"http://127.0.0.1:{ready["port"]}"
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=5)) as http:
            async with http.get(url + "/view") as response:
                view = await response.json()
                if response.status != 200 or view["you"] != "box/a":
                    raise RuntimeError("separate edge observation failed")
            async with http.post(url + "/act", json={"a": "order", "price": 30}) as response:
                action = await response.json()
                if response.status != 200 or not action["ok"]:
                    raise RuntimeError("separate edge action failed")
            async with http.get(url + "/view", headers={"X-Agent-ID": "box/b"}) as response:
                if response.status != 403:
                    raise RuntimeError("edge accepted forged agent identity")
            finished = client("runner", "finish")
            before_loss = (run_dir / "arena-inputs.jsonl").read_bytes()
            world.process.terminate()
            terminal = world.line()
            world.finish()
            if terminal.get("ok") is not True:
                raise RuntimeError("world did not close its journal cleanly")
            lost_listener = client("runner", "lost")
            socket_path.unlink(missing_ok=True)
            lost_socket = client("runner", "lost")
            async with http.post(url + "/act", json={"a": "order", "price": 30}) as response:
                loss_status = response.status
                if loss_status != 409:
                    raise RuntimeError("edge did not fail closed after world loss")
        edge.process.terminate()
        edge_terminal = edge.line()
        if edge_terminal.get("kind") != "edge-service-terminal" or edge_terminal.get("ok") is not True:
            raise RuntimeError("edge did not close")
        edge.finish()
        # Root copies only the completed host evidence, never guest output. The
        # scorer UID has no world RPC access and no access to the live journal.
        copied = directories["scorer"] / "recording"
        copied.mkdir(mode=0o700)
        os.chown(copied, UIDS["scorer"], UIDS["scorer"])
        evidence = {}
        for name in ("arena-config.json", "run.json", "arena-inputs.jsonl", "arena-events.jsonl", "arena-final.json"):
            raw = (run_dir / name).read_bytes()
            if len(raw) > 64 << 20:
                raise RuntimeError("service evidence grew beyond its cap")
            destination = copied / name
            destination.write_bytes(raw)
            os.chown(destination, UIDS["scorer"], UIDS["scorer"])
            evidence[name] = hashlib.sha256(raw).hexdigest()
        scorer = start("score", "scorer")
        scorer.send({"run_dir": str(copied)})
        replay = scorer.line()
        scorer.finish()
        if (not replay["ok"] or (run_dir / "arena-inputs.jsonl").read_bytes() != before_loss
                or sum(_decode(line)["k"] == "act" for line in before_loss.splitlines()) != 1):
            raise RuntimeError("world loss retried or altered the recorded input stream")
        return {"schema": "openswarm.services-proof.v1", "ok": True, "kernel": platform.release(),
                "guests": False, "network_isolation_claim": False,
                "processes": statuses, "run_dir": str(run_dir), "scorer_copy": str(copied),
                "stderr": {str(child.process.pid): child.stderr for child in processes if child.stderr},
                "source_hashes": {path.name: hashlib.sha256(path.read_bytes()).hexdigest()
                                  for path in (Path(__file__), *(Path(__file__).with_name(name) for name in
                                      ("services.py", "service_worker.py", "sequencer.py", "edge.py",
                                       "edge_worker.py", "evidence.py", "mcp.py")))},
                "checks": {"runner_open": opened, "edge_scope": scoped,
                           "scorer_rpc_denied": unauthorized, "http_action": action,
                           "runner_finish": finished, "world_terminal": terminal,
                           "listener_loss": lost_listener, "socket_loss": lost_socket,
                           "edge_after_loss_status": loss_status, "edge_terminal": edge_terminal},
                "evidence_sha256": evidence, "replay": replay}
    finally:
        for process in reversed(processes):
            process.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, default=Path("/opt/openswarm/service-tests"))
    parser.add_argument("--child", choices=("world", "edge", "client", "score"))
    args = parser.parse_args()
    if args.child:
        return child(args.child)
    try:
        print(json.dumps(asyncio.run(prove(args.base)), sort_keys=True))
        return 0
    except (OSError, ValueError, RuntimeError) as error:
        print(json.dumps({"ok": False, "error": str(error), "kind": type(error).__name__}))
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
