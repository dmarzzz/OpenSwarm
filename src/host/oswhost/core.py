"""Run directory, frozen configuration, typed refusals and per-step receipts.

A run lives at `.runs/host/<id>/` outside `src/`. `config.json` is written once and never
changed; every step writes `receipts/<nn>-<step>.json`. A successful receipt makes the step a
no-op on the next invocation; a failed receipt is preserved under a numbered name and the step
is retried. Nothing here prints or stores a credential: secrets are referenced by path.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import tempfile
import time
from pathlib import Path

from .setup_profile import ProfiledRemote, SetupProfile, STEPS

RECEIPT_SCHEMA = "openswarm.host.receipt.v1"
CONFIG_SCHEMA = "openswarm.host.config.v1"
RUN_ID = re.compile(r"^[a-z][a-z0-9-]{0,22}[a-z0-9]$")
# Crockford's base32, the ULID alphabet (no I, L, O, U); a rid is 26 of these (src/docs/specs/LIVE_API.md §3).
ULID_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
RID = re.compile(r"^[0-7][0-9A-HJKMNP-TV-Z]{25}$")


# The native controller's probe line (`openswarm_record::probes::ProbeSummary`'s Display, the one formatter):
# `probes: P passed, S skipped[ (reasons)], F failed[, M missing]`. The host shows it only when it has this shape.
PROBE_LINE = re.compile(r"probes: \d{1,9} passed, \d{1,9} skipped(?: \(.{1,240}\))?, \d{1,9} failed(?:, \d{1,9} missing)?")


def probe_line(value) -> str | None:
    """`value` when it is a probe line of printable characters (at most 300), else None: the controller's
    text is shown as written, never rebuilt here, so the terminal and its evidence never disagree."""
    ok = isinstance(value, str) and len(value) <= 300 and value.isprintable() and PROBE_LINE.fullmatch(value)
    return value if ok else None


def mint_rid(unix_ms: int | None = None) -> str:
    """A run id (rid): a ULID, 48 bits of unix milliseconds then 80 random bits from `os.urandom`,
    as 26 Crockford base32 characters. Minted when `run --on` plans a run, so two controllers starting
    runs in the same second never collide; the host run id (`r1016-143000`) stays the directory's name.
    The same encoding as `openswarm_record::rid` in the Rust workspace."""
    if unix_ms is None:
        unix_ms = int(time.time() * 1000)
    bits = ((unix_ms & ((1 << 48) - 1)) << 80) | int.from_bytes(os.urandom(10), "big")
    out = []
    for _ in range(26):
        out.append(ULID_ALPHABET[bits & 31])
        bits >>= 5
    return "".join(reversed(out))


class Refusal(Exception):
    """A typed refusal. `code` is stable and asserted by tests; the message is for humans."""

    def __init__(self, code: str, message: str, *, collect_after_export: bool = False):
        super().__init__(f"{code}: {message}")
        self.code = code
        # the run's collector was not run (a lease cut, or too little lease left): `run --on` runs it after the
        # evidence export, with the time left. Recorded in the failed step's receipt as well
        self.collect_after_export = collect_after_export


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def canonical(value) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def _fsync_dir(path: Path) -> None:
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_new(path: Path, value, mode: int = 0o600) -> None:
    """Create `path` exclusively; an existing file is never overwritten."""
    data = value if isinstance(value, bytes) else (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
    with os.fdopen(fd, "wb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    _fsync_dir(path.parent)


def write_atomic(path: Path, value, mode: int = 0o600) -> None:
    data = value if isinstance(value, bytes) else (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()
    fd, name = tempfile.mkstemp(dir=path.parent, prefix=".tmp-")
    try:
        os.fchmod(fd, mode)
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(name, path)
        _fsync_dir(path.parent)
    finally:
        if os.path.exists(name):
            os.unlink(name)


def read_json(path: Path, limit: int = 4 << 20):
    data = Path(path).read_bytes()
    if len(data) > limit:
        raise Refusal("bad-input", f"{path} exceeds {limit} bytes")

    def unique(pairs):
        out = {}
        for key, value in pairs:
            if key in out:
                raise Refusal("bad-input", f"{path}: duplicate field {key}")
            out[key] = value
        return out

    return json.loads(data, object_pairs_hook=unique)


def utc(ts: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ts))


class Run:
    """One host run: its directory, frozen config and injected remote transport and clock."""

    def __init__(self, root: Path, remote_factory=None, clock=time.time):
        self.root = Path(root)
        self.remote_factory = remote_factory
        self.clock = clock
        self._config = None
        self._setup_profile = None

    # -- layout ---------------------------------------------------------------------------
    @property
    def id(self) -> str:
        return self.root.name

    @property
    def receipts(self) -> Path:
        return self.root / "receipts"

    @property
    def keys(self) -> Path:
        return self.root / "keys"

    @property
    def config(self) -> dict:
        if self._config is None:
            path = self.root / "config.json"
            if not path.exists():
                raise Refusal("no-run", f"{self.root} has no config.json; start with `setup`")
            self._config = read_json(path)
        return self._config

    def remote(self, user: str = "root"):
        if self.remote_factory is None:
            raise Refusal("missing-prerequisite", "no remote transport configured")
        remote = self.remote_factory(self, user)
        return ProfiledRemote(remote, self._setup_profile) if self._setup_profile is not None else remote

    @classmethod
    def create(cls, root: Path, config: dict, **kwargs) -> "Run":
        """Freeze `config` in a new run directory, or reopen an identical one."""
        root = Path(root)
        if not RUN_ID.match(root.name):
            raise Refusal("bad-input", "run id must be 2..24 of [a-z0-9-], starting with a letter "
                          "(registration caps it at 24 so group names fit)")
        config = dict(config, schema=CONFIG_SCHEMA, run_id=root.name)
        if (root / "config.json").exists():
            existing = read_json(root / "config.json")
            frozen = {k: v for k, v in existing.items() if k != "created_at"}
            if frozen != config:
                changed = sorted(k for k in set(frozen) | set(config) if frozen.get(k) != config.get(k))
                raise Refusal("config-changed", f"run {root.name} exists with different settings "
                              f"({', '.join(changed)}); use a new run id")
            return cls(root, **kwargs)
        root.mkdir(parents=True, exist_ok=False, mode=0o700)
        for sub in ("receipts", "keys"):
            (root / sub).mkdir(mode=0o700)
        write_new(root / "config.json", dict(config, created_at=time.time()))
        return cls(root, **kwargs)

    # -- receipts -------------------------------------------------------------------------
    def receipt_path(self, index: int, step: str) -> Path:
        return self.receipts / f"{index:02d}-{step}.json"

    def receipt(self, step: str):
        for path in sorted(self.receipts.glob(f"*-{step}.json")):
            return read_json(path)
        return None

    def ok(self, step: str) -> bool:
        r = self.receipt(step)
        return bool(r and r.get("ok"))

    def config_digest(self) -> str:
        return sha256_bytes(canonical({k: v for k, v in self.config.items() if k != "created_at"}))


def run_step(run: Run, index: int, step: str, fn, proves: str, not_proven: str) -> dict:
    """Execute `fn(run)` once; on success write its receipt, on failure preserve it.

    Resume rule: an existing ok receipt bound to the same frozen config skips the step.
    A previous failed receipt is renamed `<nn>-<step>.failed-<k>.json` (first failure kept).
    """
    path = run.receipt_path(index, step)
    digest = run.config_digest()
    if path.exists():
        prior = read_json(path)
        if prior.get("ok") and prior.get("config_sha256") == digest:
            return prior
        k = 1
        while (run.receipts / f"{index:02d}-{step}.failed-{k}.json").exists():
            k += 1
        os.replace(path, run.receipts / f"{index:02d}-{step}.failed-{k}.json")
    started = run.clock()
    receipt = {"schema": RECEIPT_SCHEMA, "run_id": run.id, "step": step, "index": index,
               "config_sha256": digest, "started_at": started, "proves": proves,
               "does_not_prove": not_proven}
    profile = SetupProfile() if step in STEPS and os.environ.get("OPENSWARM_SETUP_PROFILE") == "1" else None
    prior_profile = run._setup_profile
    run._setup_profile = profile
    try:
        try:
            data = fn(run)
        finally:
            run._setup_profile = prior_profile
            if profile is not None:
                try:
                    receipt["setup_profile"] = profile.snapshot()
                except Exception:
                    receipt["setup_profile"] = {"coverage": "unavailable", "diagnostic_errors": 1}
    except Refusal as error:
        receipt.update(ok=False, finished_at=run.clock(), error={"code": error.code,
                                                                  "message": str(error)})
        if error.collect_after_export:
            receipt["error"]["collect_after_export"] = True
        write_new(path, receipt)
        raise
    except Exception as error:  # preserved as evidence, then re-raised unchanged
        receipt.update(ok=False, finished_at=run.clock(),
                       error={"code": "step-failed", "message": f"{type(error).__name__}: {error}"})
        write_new(path, receipt)
        raise
    receipt.update(ok=True, finished_at=run.clock(), data=data)
    write_new(path, receipt)
    return receipt
