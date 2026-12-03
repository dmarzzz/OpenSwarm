"""Bounded setup diagnostics, separate from native security and acceptance evidence.

The controller opts in with OPENSWARM_SETUP_PROFILE=1. Only fixed operation names,
monotonic durations and outcomes are retained. Client transport intervals include
SSH and remote work; remote intervals can nest inside
them and must not be added to them. Missing markers from older kits mean unknown
coverage, never zero remote time. No command, stdin, output or exception is stored.
Shell spans include clock-helper process overhead and are not sub-millisecond
measurements. The enclosing client/phase intervals retain that overhead too.
Egress and execute retain fixed pre-controller actions; execution polling and
post-run collection are deliberately unprofiled. The execute phase duration
still covers the whole operation, not just controller startup.
"""
from __future__ import annotations

import re
import time

SCHEMA = "openswarm.host.setup-profile.v1"
STEPS = ("transfer", "prepare", "register", "register-prepared", "egress", "execute")
LIMIT = 128
MAX_NS = 24 * 60 * 60 * 1_000_000_000
CLIENT_OPERATIONS = frozenset("""
transfer.copy transfer.rsync transfer.ownership transfer.readback transfer.verify
prepare.spec prepare.admission prepare.provider-key prepare.incomplete prepare.world-drive
prepare.faults prepare.sentinels prepare.exists prepare.native prepare.readback
register.bootstrap-script register.ssh-test register.ssh-config register.verify
register.exists register.bootstrap register.key-remove register.key-readback
register.controller-key register.controller-identity register.descriptor register.world-drive
register.controller-finalize egress.provider
execute.nonroot-check execute.config-write execute.detached-state execute.detached-start
""".split())
REMOTE_OPERATIONS = frozenset("""
bootstrap.accounts-plan bootstrap.accounts-apply bootstrap.register bootstrap.tmpfiles
bootstrap.daemon-reload bootstrap.descriptor-protect bootstrap.activation bootstrap.readiness
accounts.inputs accounts.hash-artifacts accounts.plan
register.inputs register.hash-artifacts register.plan register.write-files
kit.verify kit.prepare
""".split())
MARKER = re.compile(rb"OSW_SETUP_V1 ([a-z.-]{1,64}) ([0-9]{1,15}) (ok|failed)")


class SetupProfile:
    """One setup phase; diagnostic failures cannot replace the operation outcome."""

    def __init__(self, clock=time.monotonic_ns):
        self.clock = clock
        self.errors = 0
        self.dropped = 0
        self.stderr_at_limit = 0
        self.actions = []
        self.remote = []
        self.started = self.now()

    def now(self):
        try:
            value = self.clock()
            if type(value) is int and value >= 0:
                return value
            self.errors += 1
            return None
        except Exception:
            self.errors += 1
            return None

    @staticmethod
    def duration(start, end):
        return end - start if start is not None and end is not None and 0 <= end - start <= MAX_NS else None

    def call(self, operation, transport, fn, *args, **kwargs):
        if not isinstance(operation, str) or operation not in CLIENT_OPERATIONS:
            return fn(*args, **kwargs)
        start = self.now()
        result = None
        outcome = "exception"
        try:
            result = fn(*args, **kwargs)
            outcome = "ok" if result.rc == 0 else "failed"
            return result
        finally:
            # In particular, malformed marker data must not hide the original
            # refusal, timeout or exception from the transport.
            try:
                if len(self.actions) >= LIMIT:
                    self.dropped += 1
                else:
                    seq = len(self.actions)
                    self.actions.append({"sequence": seq, "operation": operation,
                                         "transport": transport, "outcome": outcome,
                                         "start_offset_ns": self.duration(self.started, start),
                                         "elapsed_ns": self.duration(start, self.now())})
                    if result is not None:
                        self.markers(result.err, seq)
            except Exception:
                self.errors += 1

    def markers(self, stderr, sequence):
        if not isinstance(stderr, bytes):
            self.errors += 1
            return
        # Transports already bound stderr, but enforce the boundary here too.
        # An exactly full transport buffer can already have lost its beginning.
        if len(stderr) >= 65536:
            self.stderr_at_limit += 1
        for line in stderr[-65536:].splitlines():
            match = MARKER.fullmatch(line)
            if match is None:
                continue
            operation = match[1].decode("ascii")
            elapsed = int(match[2])
            if operation not in REMOTE_OPERATIONS or elapsed > MAX_NS:
                continue
            if len(self.remote) >= LIMIT:
                self.dropped += 1
                continue
            self.remote.append({"client_sequence": sequence, "operation": operation,
                                "elapsed_ns": elapsed, "outcome": match[3].decode("ascii")})

    def snapshot(self):
        return {"schema": SCHEMA, "source": "controller-diagnostics", "sealed": False,
                "clock": "monotonic", "elapsed_ns": self.duration(self.started, self.now()),
                "client_actions": self.actions, "remote_operations": self.remote,
                "remote_coverage": ("incomplete" if self.errors or self.dropped or self.stderr_at_limit
                                    else "observed" if self.remote else "absent"),
                "dropped_records": self.dropped, "stderr_at_limit": self.stderr_at_limit,
                "diagnostic_errors": self.errors}


class ProfiledRemote:
    """Consume fixed diagnostic labels without passing them into the transport API."""

    def __init__(self, remote, profile=None):
        self.remote, self.profile = remote, profile

    @classmethod
    def wrap(cls, remote):
        """Accept labels on direct workflow calls without changing Run.remote outside a step."""
        return remote if isinstance(remote, cls) else cls(remote)

    def __getattr__(self, name):
        return getattr(self.remote, name)

    def _call(self, method, operation, *args, **kwargs):
        fn = getattr(self.remote, method)
        if self.profile is None:
            return fn(*args, **kwargs)
        try:
            transport = getattr(self.remote, "profile_transport", "unknown")
        except Exception:
            self.profile.errors += 1
            transport = "unknown"
        if transport not in ("ssh", "local", "simulated"):
            transport = "unknown"
        return self.profile.call(operation, transport, fn, *args, **kwargs)

    def run(self, *args, operation=None, **kwargs):
        return self._call("run", operation, *args, **kwargs)

    def push_tree(self, *args, operation=None, **kwargs):
        return self._call("push_tree", operation, *args, **kwargs)


def exported(run):
    """Off-host receipt diagnostics; old or unexecuted phases have explicit absence."""
    phases = {}
    for step in STEPS:
        receipt = run.receipt(step)
        profile = (receipt or {}).get("setup_profile")
        coverage = "absent" if profile is None else "observed" if profile.get("schema") == SCHEMA else "unavailable"
        phases[step] = {"coverage": coverage,
                        "ok": (receipt or {}).get("ok"), "profile": profile}
    return {"schema": SCHEMA, "source": "controller-receipts", "sealed": False, "phases": phases}
