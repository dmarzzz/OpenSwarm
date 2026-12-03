#!/usr/bin/env python3
"""Run the source-checkout Docker prototype and its local Live API together.

Requires Python 3.11+. The default scripted spec makes no model calls.
Each invocation owns a new private session directory and only its own children.
The directory is retained on success, failure and interruption. Container cleanup
belongs to `openswarm run`; forced termination cannot establish teardown proof.
"""

from __future__ import annotations

import argparse
import ipaddress
import json
import os
import secrets
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit

try:
    import tomllib
except ImportError:
    tomllib = None

REPO = Path(__file__).resolve().parents[3]
POLL = 0.05
MAX_STARTUP_LOG = 1 << 20


class LaunchError(Exception):
    """A launcher prerequisite or child lifecycle failure, with safe diagnostic text."""


class Interrupted(Exception):
    def __init__(self, signum):
        self.signum = signum


def require(condition, message):
    if not condition:
        raise LaunchError(message)


def bind_address(value, allow_zero=True):
    """Only literal loopback addresses; no host resolution or environment proxy."""
    try:
        parsed = urlsplit("//" + value)
        address = ipaddress.ip_address(parsed.hostname or "")
        port = parsed.port
    except ValueError:
        raise LaunchError("--bind must be a literal loopback IP and port") from None
    require(
        address.is_loopback
        and port is not None
        and (allow_zero or port != 0)
        and not parsed.path
        and not parsed.query
        and not parsed.fragment
        and parsed.username is None
        and parsed.password is None,
        "--bind must be a literal loopback IP and port",
    )
    host = f"[{address}]" if address.version == 6 else str(address)
    return f"{host}:{port}"


def read_json(path):
    """An incomplete atomic projection is not yet ready, never a fallback to another run."""
    if path.is_symlink() or not path.is_file() or path.stat().st_size > MAX_STARTUP_LOG:
        return None
    try:
        value = json.loads(path.read_bytes())
        return value if isinstance(value, dict) else None
    except (OSError, ValueError):
        return None


def load_spec(path):
    require(tomllib is not None, "Python 3.11+ is required; run this script with python3.11 or newer")
    try:
        with path.open("rb") as stream:
            spec = tomllib.load(stream)
    except (OSError, ValueError):
        raise LaunchError("cannot read a valid TOML spec") from None
    require(spec.get("sandbox", {}).get("kind") == "docker", "prototype launcher requires sandbox.kind = 'docker'")
    require(spec.get("observe", {}).get("live", True) is True, "prototype launcher requires observe.live = true")
    return spec


def validate_spec(binary, spec_path, env):
    """Use the launcher's shared CLI contract before creating any run resources."""
    result = subprocess.run(
        [str(binary), "check", str(spec_path)],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        cwd=REPO,
        env=env,
        timeout=30,
    )
    require(len(result.stdout) <= MAX_STARTUP_LOG, "openswarm check output exceeded its bound")
    diagnostic = result.stdout.decode("utf-8", errors="replace").strip()
    require(
        result.returncode == 0,
        f"openswarm check rejected the spec:\n{diagnostic or 'no diagnostic was returned'}",
    )
    return result.stdout


class Children:
    def __init__(self, session, env):
        self.session = session
        self.env = env
        self.items = {}
        self.logs = []
        self.forced = []

    def start(self, name, argv):
        require(name not in self.items, "duplicate owned child")
        log = (self.session / f"{name}.log").open("xb", buffering=0)
        self.logs.append(log)
        child = subprocess.Popen(
            [str(arg) for arg in argv],
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            cwd=REPO,
            env=self.env,
            start_new_session=True,
        )
        self.items[name] = child
        return child

    def healthy(self, name):
        code = self.items[name].poll()
        require(code is None, f"{name} exited early ({code}); see {name}.log")

    def wait(self, name, timeout, watch=()):
        deadline = time.monotonic() + timeout
        child = self.items[name]
        while child.poll() is None:
            for other in watch:
                self.healthy(other)
            require(time.monotonic() < deadline, f"{name} exceeded its deadline; see {name}.log")
            time.sleep(POLL)
        return child.returncode

    def shutdown(self, run_grace=600):
        # The orchestrator needs the first signal itself so it can close, drain and remove its
        # containers. Killing it immediately would discard that cleanup owner.
        order = (["run"] if "run" in self.items else []) + [name for name in self.items if name != "run"]
        for name in order:
            child = self.items[name]
            if child.poll() is not None:
                continue
            if name == "run":
                print(
                    f"Closing the owned run; allowing up to {run_grace:g}s for teardown.", file=sys.stderr, flush=True
                )
            try:
                child.send_signal(signal.SIGTERM)
            except ProcessLookupError:
                continue
            grace = run_grace if name == "run" else 5
            deadline = time.monotonic() + grace
            while child.poll() is None and time.monotonic() < deadline:
                time.sleep(POLL)
            if child.poll() is None:
                self.forced.append(name)
                # Each launcher child has its own session. This never targets another run.
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait(timeout=5)
        for log in self.logs:
            log.close()


def provider_ready(children, timeout):
    deadline = time.monotonic() + timeout
    log = children.session / "provider.log"
    while True:
        children.healthy("provider")
        require(log.stat().st_size <= MAX_STARTUP_LOG, "provider startup log exceeded its bound")
        for raw in log.read_bytes().splitlines():
            try:
                value = json.loads(raw)
            except (ValueError, UnicodeError):
                continue
            if isinstance(value, dict) and value.get("ok") is True and isinstance(value.get("provider"), str):
                return "http://" + bind_address(value["provider"], allow_zero=False)
        require(time.monotonic() < deadline, "provider did not report a ready address; see provider.log")
        time.sleep(POLL)


def discover_run(children, timeout):
    """Only the fresh session's immediate children can belong to this invocation."""
    deadline = time.monotonic() + timeout
    while True:
        children.healthy("provider")
        found = []
        for path in children.session.iterdir():
            if path.is_symlink() or not path.is_dir():
                continue
            config, plan = read_json(path / "config.json"), read_json(path / "plan.json")
            if config is not None and plan is not None:
                require(plan.get("sandbox", {}).get("kind") == "docker", "created run is not Docker")
                found.append(path)
        require(len(found) <= 1, "multiple runs appeared in the owned session")
        if found:
            return found[0]
        code = children.items["run"].poll()
        require(code is None, f"run exited before publishing its plan ({code}); see run.log")
        require(time.monotonic() < deadline, "run did not publish its plan before the deadline; see run.log")
        time.sleep(POLL)


def wait_run(children, timeout):
    deadline = time.monotonic() + timeout
    child = children.items["run"]
    while child.poll() is None:
        children.healthy("provider")
        code = children.items["collector"].poll()
        require(code in (None, 0), f"collector failed ({code}); see collector.log")
        require(time.monotonic() < deadline, "run exceeded its deadline; see run.log")
        time.sleep(POLL)
    return child.returncode


def parser():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("spec", nargs="?", type=Path, default=REPO / "src/rust/examples/prototype.toml")
    p.add_argument("--bin", default=os.environ.get("OPENSWARM_BIN", "openswarm"), help="built openswarm binary")
    p.add_argument("--image", help="guest image override; otherwise use the spec")
    p.add_argument("--runs", type=Path, default=REPO / ".runs/docker-prototype", help="parent for a new owned session")
    p.add_argument("--bind", default="127.0.0.1:0", help="literal loopback address; port 0 chooses a free port")
    p.add_argument(
        "--startup-timeout",
        type=float,
        default=900,
        help="seconds for provider/run-plan readiness, including image pull",
    )
    p.add_argument("--seal-timeout", type=float, default=120, help="seconds for collector seal after run exits")
    p.add_argument("--run-timeout", type=float, help="seconds after plan; default world duration plus 1200")
    p.add_argument(
        "--shutdown-timeout", type=float, default=600, help="seconds for owned run teardown before forced termination"
    )
    p.add_argument(
        "--check-data", action="store_true", help="check full data parity; use prototype-models.toml for mock calls"
    )
    p.add_argument("--exit-after-run", action="store_true", help="stop the API after seal and optional parity check")
    return p


def launch(args):
    require(sys.platform in ("darwin", "linux"), "the Docker prototype launcher supports macOS and Linux")
    bind = bind_address(args.bind)
    spec_path = args.spec.expanduser().resolve()
    spec = load_spec(spec_path)
    for timeout in (args.startup_timeout, args.seal_timeout, args.run_timeout, args.shutdown_timeout):
        require(timeout is None or 0 < timeout <= 172800, "timeouts must be in (0, 172800] seconds")
    binary = shutil.which(os.path.expanduser(args.bin))
    require(binary is not None, "openswarm binary not found; set --bin or OPENSWARM_BIN")
    binary = Path(binary).resolve()
    env = os.environ.copy()
    env["OPENSWARM_DEV_ROOT"] = str(REPO / "src/rust")
    check_output = validate_spec(binary, spec_path, env)
    args.runs.expanduser().mkdir(parents=True, exist_ok=True)
    session = args.runs.expanduser().resolve() / (
        time.strftime("session-%Y%m%dT%H%M%SZ", time.gmtime()) + "-" + secrets.token_hex(4)
    )
    session.mkdir(mode=0o700)
    print("PROTOTYPING USE ONLY — Docker shares a kernel; security acceptance is false.", flush=True)
    print(f"Session evidence: {session}", flush=True)
    (session / "host.json").write_text(
        json.dumps({"profile": "dev", "securityAccepted": False, "sandbox": ["docker"]}) + "\n"
    )
    (session / "check.log").write_bytes(check_output)
    children = Children(session, env)
    status = {"ok": False, "prototypeOnly": True, "securityAcceptance": False}
    try:
        children.start("provider", [binary, "provider", "--runs", session, "--bind", bind])
        url = provider_ready(children, args.startup_timeout)
        print(f"Live API: {url}/v1/host", flush=True)
        status["apiUrl"] = url
        argv = [binary, "run", "--runs", session]
        if args.image:
            argv += ["--image", args.image]
        argv.append(spec_path)
        children.start("run", argv)
        run = discover_run(children, args.startup_timeout)
        print(f"Run directory: {run}", flush=True)
        print(f"Run API: {url}/v1/runs/{run.name}", flush=True)
        status["run"] = run.name
        children.start("collector", [binary, "collector", run])
        duration = spec.get("world", {}).get("duration_s", 60)
        run_timeout = args.run_timeout or float(duration) + 1200
        run_code = wait_run(children, run_timeout)
        collector_code = children.wait("collector", args.seal_timeout, watch=("provider",))
        children.healthy("provider")
        row = read_json(run / "live/row.json")
        manifest = read_json(run / "manifest.json")
        require(collector_code == 0, "collector failed to seal; see collector.log")
        require(row is not None and row.get("state") in ("sealed", "failed"), "collector exited without a terminal row")
        require(manifest is not None, "run exited without a manifest")
        require(
            run_code == 0 and row.get("ok") is True and manifest.get("outcome", {}).get("ok") is True,
            f"run failed ({run_code}); retained run.log and run records",
        )
        if args.check_data:
            checker = Path(__file__).with_name("check-docker-data.py")
            children.start("data-check", [sys.executable, "-IB", checker, "--run", run, "--url", url])
            require(
                children.wait("data-check", 240, watch=("provider",)) == 0,
                "data parity failed; see data-check.log (requires recorded mock/model calls)",
            )
            print(f"Data parity passed: {session / 'data-check.log'}", flush=True)
        status["ok"] = True
        print(
            "Run sealed. Raw logs remain in the run directory; the API serves the v1 event/body contract.", flush=True
        )
        if not args.exit_after_run:
            print("API is serving; press Ctrl-C to stop it. Evidence will be retained.", flush=True)
            while True:
                children.healthy("provider")
                time.sleep(0.2)
        return 0
    except (KeyboardInterrupt, Interrupted):
        status["interrupted"] = True
        raise
    except (LaunchError, OSError, subprocess.SubprocessError):
        status["ok"] = False
        raise
    finally:
        # Finish the owned run's graceful teardown even if the operator presses Ctrl-C twice.
        previous = {s: signal.signal(s, signal.SIG_IGN) for s in (signal.SIGINT, signal.SIGTERM)}
        try:
            children.shutdown(args.shutdown_timeout)
            status["children"] = {"check": 0, **{name: child.poll() for name, child in children.items.items()}}
            status["forced"] = children.forced
            (session / "launcher.json").write_text(json.dumps(status, indent=2) + "\n")
            if "run" in children.forced:
                print(
                    "Run required forced termination; container teardown is unverified. Inspect retained evidence.",
                    file=sys.stderr,
                )
        finally:
            for sig, handler in previous.items():
                signal.signal(sig, handler)


def main(argv=None):
    def interrupted(signum, _frame):
        raise Interrupted(signum)

    previous = signal.signal(signal.SIGTERM, interrupted)
    try:
        return launch(parser().parse_args(argv))
    except (KeyboardInterrupt, Interrupted) as exc:
        print("Stopped. Session evidence retained.", file=sys.stderr)
        return 128 + (exc.signum if isinstance(exc, Interrupted) else signal.SIGINT)
    except (LaunchError, OSError, subprocess.SubprocessError) as exc:
        print(f"Prototype launcher failed: {exc}", file=sys.stderr)
        return 1
    finally:
        signal.signal(signal.SIGTERM, previous)


if __name__ == "__main__":
    sys.exit(main())
