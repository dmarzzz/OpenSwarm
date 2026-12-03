"""External trial state, independent of candidate code and archive wire schemas.

This initial adapter is exercised with local fixtures only. Persistent claims are
deliberately left behind after a crash. Native recovery must verify cleanup and
obtain a fenced archive-idle receipt before an operator releases a claim.
"""

from __future__ import annotations

from dataclasses import asdict, dataclass
from functools import wraps
import hashlib
import json
import math
import os
from pathlib import Path
import re
from threading import RLock
import time
from typing import Callable


class Refused(ValueError):
    """The trial cannot safely advance; its existing evidence is retained."""


def _serialized(method):
    """Keep admission, durable append and state mutation in one critical section."""
    @wraps(method)
    def locked(self, *args, **kwargs):
        with self._lock:
            return method(self, *args, **kwargs)
    return locked


def _name(value: str) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,95}", value):
        raise Refused("invalid identifier")
    return value


def _sync_dir(path: Path) -> None:
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@dataclass(frozen=True)
class Budget:
    """Finite admission limits; retention has a separate deadline from work TTL."""

    max_model_attempts: int
    ttl_s: float
    setup_s: float
    work_s: float
    replay_s: float
    retention_s: float

    def __post_init__(self):
        if type(self.max_model_attempts) is not int or not 1 <= self.max_model_attempts <= 100_000:
            raise Refused("invalid model-attempt budget")
        for name in ("ttl_s", "setup_s", "work_s", "replay_s", "retention_s"):
            value = getattr(self, name)
            if isinstance(value, bool) or not isinstance(value, (float, int)) or not math.isfinite(value) or value <= 0:
                raise Refused("invalid time budget")


@dataclass(frozen=True)
class Binding:
    """Identity from the external lease/run owner, never guest-supplied identity."""

    host: str
    lease: str
    trial: str

    def __post_init__(self):
        for value in (self.host, self.lease, self.trial):
            _name(value)


@dataclass(frozen=True)
class CleanupReadback:
    """Adapter input, not an assertion that these fields prove native cleanup."""

    binding: Binding
    remaining_entities: tuple[str, ...]


@dataclass(frozen=True)
class ArchiveIdle:
    """Harness interface; A13 owns the actual archive receipt and fencing protocol."""

    binding: Binding
    generation: int
    packing: int = 0
    uploads: int = 0
    fallback_pulls: int = 0
    retries: int = 0


class Trial:
    """One durable attempt and one persistent host claim in a private campaign root.

    All supervisors of a host must share this root. This does not lock a remote
    host against unrelated campaigns. An interrupted owner cannot resume or
    silently reclaim its claim: recovery is a later native-adapter responsibility.
    The ledger contains only bounded identifiers/counters, never model bodies.
    """

    def __init__(self, root: Path, binding: Binding, budget: Budget,
                 clock_ns: Callable[[], int] = time.monotonic_ns):
        self._lock = RLock()
        self.root = root
        self.binding = binding
        self.budget = budget
        self.clock_ns = clock_ns
        self.phase = "planned"
        self.first_failure: str | None = None
        self.model_attempts = 0
        self.archive_generation = 0
        self._archive_notifications = 0
        self._retention_expired = False
        self._seq = 0
        self._start_ns = clock_ns()
        self._phase_start_ns = self._start_ns
        self._last_ns = self._start_ns
        self._closed = False
        self._storage_failed = False
        self._execution_digest: str | None = None
        self._local_commands = 0
        self._local_pending = set()
        self._retention_pending = None
        self._native_bound = False
        root.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.directory = root / "trials" / binding.trial
        self.directory.parent.mkdir(exist_ok=True)
        self.directory.mkdir(mode=0o700)  # Never overwrite a failed or successful attempt.
        _sync_dir(self.directory.parent)
        self._ledger = (self.directory / "ledger.jsonl").open("xb", buffering=0)
        self._append("planned", binding=asdict(binding), budget=asdict(budget), proof_scope="fixture")
        _sync_dir(self.directory)
        hosts = root / "hosts"
        hosts.mkdir(exist_ok=True)
        self.claim = hosts / hashlib.sha256(binding.host.encode()).hexdigest()
        try:
            self.claim.mkdir(mode=0o700)
        except FileExistsError:
            self.fail("HOST_ALREADY_CLAIMED")
            self.close()
            raise Refused("host already claimed; refused attempt retained") from None
        _sync_dir(hosts)
        with (self.claim / "owner.json").open("x") as owner:
            json.dump(asdict(binding), owner, sort_keys=True)
            owner.flush()
            os.fsync(owner.fileno())
        _sync_dir(self.claim)
        self._append("claimed")

    @_serialized
    def _now(self) -> int:
        value = self.clock_ns()
        if type(value) is not int or value < self._last_ns:
            raise Refused("monotonic clock regressed")
        self._last_ns = value
        return value

    @_serialized
    def _append(self, event: str, **fields) -> None:
        if self._closed:
            raise Refused("trial ledger closed")
        if self._storage_failed:
            raise Refused("trial ledger storage failed; claim retained")
        # Each admitted model attempt contributes one row. The fixed transition
        # API needs fewer than 32 additional rows, even when every gate fails.
        if self._seq >= self.budget.max_model_attempts + 64:
            raise Refused("trial ledger row limit reached; claim retained")
        row = {"seq": self._seq, "elapsed_ns": self._now() - self._start_ns,
               "event": event, **fields}
        data = (json.dumps(row, sort_keys=True, allow_nan=False) + "\n").encode()
        if len(data) > 4096:
            raise Refused("trial ledger row exceeds bound")
        try:
            written = self._ledger.write(data)
            if written != len(data):
                raise OSError("short ledger write; claim retained")
            os.fsync(self._ledger.fileno())
        except OSError:
            # A write or fsync failure has an unknown persistence outcome. Never
            # retry the same sequence or admit more work on this process state.
            self._storage_failed = True
            raise
        self._seq += 1

    @_serialized
    def advance(self, phase: str) -> None:
        expected = {"planned": "setup", "setup": "work", "work": "replay", "replay": "retention",
                    "controller": "retention"}
        if self._local_pending or self.first_failure or expected.get(self.phase) != phase:
            raise Refused("invalid trial phase transition")
        self.check_deadline()
        self._append("phase", phase=phase)
        self.phase = phase
        self._phase_start_ns = self._last_ns

    def _record_retention_expiry(self, now: int) -> bool:
        if now - self._phase_start_ns < self.budget.retention_s * 1e9:
            return False
        if not self._retention_expired:
            self._append("retention_deadline_expired")
            self._retention_expired = True
            if self.first_failure is None:
                self.first_failure = "DEADLINE_RETENTION"
        return True

    @_serialized
    def check_deadline(self) -> None:
        if (self.first_failure and self.phase != "retention") or self.phase == "released":
            raise Refused("trial stopped")
        now = self._now()
        if self.phase != "retention" and now - self._start_ns >= self.budget.ttl_s * 1e9:
            self.fail("WORKLOAD_TTL_EXPIRED")
            raise Refused("workload TTL expired; evidence and host claim retained")
        if self.phase in ("setup", "work", "replay", "retention"):
            if now - self._phase_start_ns >= getattr(self.budget, self.phase + "_s") * 1e9:
                failed_phase = self.phase
                if failed_phase == "retention":
                    self._record_retention_expiry(now)
                else:
                    self.fail("DEADLINE_" + failed_phase.upper())
                raise Refused(f"{failed_phase} deadline expired; evidence and host claim retained")

    @_serialized
    def bind_execution_manifest(self, data: bytes) -> str:
        """Retain caller-validated canonical inputs before setup or dispatch.

        Binding bytes records no operational readiness or permission. The
        performance contract validates their schema; this method owns durability.
        There is no overwrite or resume path after a partially persisted binding.
        """
        if self.phase != "planned" or self._execution_digest is not None or self.model_attempts:
            raise Refused("execution manifest must bind once before setup")
        if self._storage_failed or self._closed:
            raise Refused("trial ledger unavailable for manifest binding")
        if type(data) is not bytes or not 1 <= len(data) <= 65_536:
            raise Refused("execution manifest byte bound invalid")
        self.check_deadline()
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        try:
            descriptor = os.open(self.directory / "execution.json", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(descriptor, "wb", buffering=0) as output:
                if output.write(data) != len(data):
                    raise OSError("short manifest write; claim retained")
                os.fchmod(output.fileno(), 0o400)
                os.fsync(output.fileno())
            _sync_dir(self.directory)
            self._append("execution_manifest_bound", sha256=digest, bytes=len(data))
        except OSError:
            self._storage_failed = True
            raise
        self._execution_digest = digest
        return digest

    def _model_metadata(self, value: dict | None) -> dict:
        if self._execution_digest is None:
            if value is not None:
                raise Refused("model metadata requires a bound execution manifest")
            return {}
        names = {"manifest_sha256", "call", "upstream_attempt", "agent", "episode", "auxiliary",
                 "provider", "model", "settings_sha256", "input_tokens", "output_tokens", "micro_usd"}
        if type(value) is not dict or value.keys() != names:
            raise Refused("bound trial requires exact model reservation metadata")
        value = value.copy()
        if value["manifest_sha256"] != self._execution_digest:
            raise Refused("model reservation manifest digest differs")
        for key in ("call", "provider"):
            _name(value[key])
        if (not isinstance(value["model"], str)
                or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}", value["model"])
                or "://" in value["model"]):
            raise Refused("model reservation name invalid")
        if not isinstance(value["settings_sha256"], str) or not re.fullmatch(r"sha256:[0-9a-f]{64}", value["settings_sha256"]):
            raise Refused("model reservation settings pin invalid")
        for key in ("upstream_attempt", "input_tokens", "output_tokens", "micro_usd"):
            if type(value[key]) is not int or not 1 <= value[key] <= 2**63 - 1:
                raise Refused("model reservation integer invalid")
        if value["upstream_attempt"] != 1:
            raise Refused("upstream retry unsupported")
        if value["auxiliary"] is None:
            if any(type(value[key]) is not int or not 1 <= value[key] <= 100 for key in ("agent", "episode")):
                raise Refused("model reservation agent or episode invalid")
        elif (value["auxiliary"] not in ("guest_runtime", "host_probe")
              or value["agent"] is not None or value["episode"] is not None):
            raise Refused("model reservation auxiliary scope invalid")
        return {"reservation": value}

    @_serialized
    def reserve_model_attempt(self, *, reservation: dict | None = None) -> int:
        """Reserve before sending; retain bounded inputs when a manifest is bound.

        Timeout, refusal and invalid output still spend the attempt. The caller
        owns semantic allocation checks; a bound trial cannot omit its metadata.
        """
        if self.phase != "work":
            raise Refused("model attempt outside work phase")
        self.check_deadline()
        metadata = self._model_metadata(reservation)
        if self.model_attempts >= self.budget.max_model_attempts:
            self.fail("MODEL_ATTEMPT_BUDGET_EXHAUSTED")
            raise Refused("model attempt budget exhausted")
        attempt = self.model_attempts + 1
        self._append("model_attempt_reserved", attempt=attempt, **metadata)
        self.model_attempts = attempt
        return attempt

    @_serialized
    def bind_native(self, data: bytes) -> str:
        """Bind native control inputs; this never grants dispatch or host reuse authority."""
        if self.phase != "planned" or self._native_bound or self._local_commands:
            raise Refused("native binding must precede setup")
        if type(data) is not bytes or not 1 <= len(data) <= 16_384:
            raise Refused("native binding byte bound invalid")
        self.check_deadline()
        digest = hashlib.sha256(data).hexdigest()
        try:
            with (self.directory / "native.json").open("xb", buffering=0) as sink:
                os.fchmod(sink.fileno(), 0o400)
                if sink.write(data) != len(data):
                    raise OSError("short native binding write")
                os.fsync(sink.fileno())
            _sync_dir(self.directory)
            self._append("native_bound", sha256=digest, bytes=len(data), native_acceptance=False)
        except OSError:
            self._storage_failed = True
            raise
        self._native_bound = True
        return digest

    @_serialized
    def begin_controller_envelope(self) -> None:
        """Native controller spans setup/work/replay; only total TTL applies here.

        This explicitly leaves the finer authoritative phase cut unavailable. It
        does not relabel the whole controller envelope as the work deadline.
        """
        if not self._native_bound or self.phase != "setup" or self._local_pending or self.first_failure:
            raise Refused("native controller envelope cannot start")
        self.check_deadline()
        self._append("phase", phase="controller", authoritative_phase_cut=False)
        self.phase = "controller"
        self._phase_start_ns = self._last_ns

    @_serialized
    def reserve_local_command(self, command_digest: str, *, retention: bool = False) -> tuple[int, int, str]:
        """Durably admit one of at most eight commands, including retention.

        Explicit retention admission uses only its separate deadline. An unknown
        workload launcher remains pending but cannot prevent a bounded cleanup
        command. Its pending identity is never cleared by that later command.
        """
        if self.clock_ns is not time.monotonic_ns:
            raise Refused("local execution requires the real monotonic clock")
        if type(retention) is not bool:
            raise Refused("invalid command lane")
        if retention:
            if self.phase != "retention" or self._retention_pending is not None:
                raise Refused("retention command outside retention or still pending")
        elif self.phase not in ("setup", "work", "replay", "controller") or self._local_pending:
            raise Refused("local execution outside phase or cleanup still pending")
        if self._local_commands >= 8 or not re.fullmatch(r"[0-9a-f]{64}", command_digest):
            raise Refused("local execution bound or digest invalid")
        self.check_deadline()
        ttl = self._start_ns + int(self.budget.ttl_s * 1e9)
        if retention:
            deadline = self._phase_start_ns + int(self.budget.retention_s * 1e9)
            code = "DEADLINE_RETENTION"
        elif self.phase == "controller":
            deadline, code = ttl, "WORKLOAD_TTL_EXPIRED"
        else:
            phase = self._phase_start_ns + int(getattr(self.budget, self.phase + "_s") * 1e9)
            deadline = min(ttl, phase)
            code = "WORKLOAD_TTL_EXPIRED" if ttl <= phase else "DEADLINE_" + self.phase.upper()
        number = self._local_commands + 1
        self._append("local_command_reserved", number=number, command_digest=command_digest,
                     deadline_ns=deadline, deadline_code=code, retention=retention,
                     proof_scope="trusted_local_process_group")
        self._local_commands = number
        self._local_pending.add(number)
        if retention:
            self._retention_pending = number
        return number, deadline, code

    @_serialized
    def finish_local_command(self, number: int, failure: str | None, cleanup: bool) -> None:
        """A later cleanup command cannot clear a prior unknown launcher."""
        if number not in self._local_pending:
            raise Refused("local command identity mismatch")
        if failure is not None:
            self.fail(failure)
        self._append("local_command_finished", number=number, cleanup=cleanup,
                     native_acceptance=False)
        if cleanup:
            self._local_pending.remove(number)
            if self._retention_pending == number:
                self._retention_pending = None

    @_serialized
    def fail(self, code: str) -> None:
        """Keep the first failure; failure never authorizes deletion or host reuse."""
        if not re.fullmatch(r"[A-Z][A-Z0-9_]{0,95}", code):
            raise Refused("invalid failure code")
        if self.phase == "released":
            raise Refused("trial already released")
        if self.first_failure is None:
            self._append("failed", code=code, during=self.phase)
            self.first_failure = code
            self.phase = "retention"
            self._phase_start_ns = self._last_ns

    @_serialized
    def archive_work_queued(self, generation: int) -> None:
        """Invalidate an earlier idle snapshot before additional archive work."""
        if self.phase != "retention" or type(generation) is not int or generation <= self.archive_generation:
            raise Refused("invalid archive generation")
        # Keep queue notifications bounded. The native adapter must aggregate
        # archive changes; the harness is not an archive event stream.
        if self._archive_notifications >= 16 or generation > 2**63 - 1:
            raise Refused("archive generation budget exceeded; claim retained")
        self._append("archive_work_queued", generation=generation)
        self.archive_generation = generation
        self._archive_notifications += 1

    @_serialized
    def release_fixture_host(self, cleanup: CleanupReadback, idle: ArchiveIdle) -> None:
        """Exercise gate logic with fixtures, without claiming native acceptance.

        Native integration must use independently checked root/provider evidence
        and an archive-side idle/reuse fence. Snapshot comparison alone cannot
        prevent external work from queuing immediately after the read.
        """
        if self._native_bound:
            raise Refused("native host release requires the unavailable A13 fence")
        if self._local_pending:
            raise Refused("local execution cleanup remains pending")
        if self.phase != "retention" or self.archive_generation == 0:
            raise Refused("retention has not reached an archive generation")
        if cleanup.binding != self.binding or idle.binding != self.binding:
            raise Refused("receipt identity mismatch")
        if type(cleanup.remaining_entities) is not tuple or cleanup.remaining_entities:
            raise Refused("owned entities remain")
        counters = (idle.packing, idle.uploads, idle.fallback_pulls, idle.retries)
        if any(type(value) is not int or value != 0 for value in counters):
            raise Refused("archive work remains or counter is invalid")
        if type(idle.generation) is not int or idle.generation != self.archive_generation:
            raise Refused("stale archive idle generation")
        owner_path = self.claim / "owner.json"
        if json.loads(owner_path.read_text()) != asdict(self.binding):
            raise Refused("host claim owner changed")
        # Missing the retention deadline makes this attempt ineligible, but does
        # not forbid a later verified cleanup/release. Keep the first failure.
        self._record_retention_expiry(self._now())
        self._append("fixture_release", generation=idle.generation,
                     first_failure=self.first_failure, native_acceptance=False)
        owner_path.unlink()
        self.claim.rmdir()
        _sync_dir(self.claim.parent)
        self.phase = "released"

    @_serialized
    def close(self) -> None:
        """Closing a process does not remove the durable claim or attempt."""
        if not self._closed:
            self._ledger.close()
            self._closed = True
