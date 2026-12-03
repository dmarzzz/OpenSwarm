"""Performance-owned execution inputs and conservative admission, independent of A14.

Validation proves internal consistency, never permission, credentials, native
readiness or archive acceptance. Every attempted provider request needs a durable
Trial reservation; this module does not send requests or recover live trials.
"""

from __future__ import annotations

from dataclasses import asdict, dataclass
import hashlib
import json
from pathlib import Path
import re
from threading import RLock

from .profile import Profile, ProfileError
from ..supervisor import Budget, Refused, Trial

SCHEMA = "openswarm.performance-execution/1"
MAX_BYTES = 65_536
MAX_DEPTH = 12
MAX_INT = 2**63 - 1
OPS = (
    "model.call",
    "world.act",
    "world.view",
    "world.wait",
    "world.messages",
    "world.rules",
    "mcp",
)
AUXILIARY = ("guest_setup", "guest_runtime", "host_probe")
PIN_NAMES = {
    "workload",
    "host_profile",
    "kit",
    "agent_image",
    "world_image",
    "probe_set",
    "evaluator",
    "inventory",
    "decoder",
    "decision_schema",
    "price_quote",
    "template",
}
FIELDS = {
    "schema",
    "mode",
    "campaign",
    "trial",
    "role",
    "seed",
    "profile",
    "profile_sha256",
    "expected_work",
    "pins",
    "model",
    "budget",
    "retention",
    "cache_policy",
    "traffic",
    "required_observations",
}


class ManifestError(ValueError):
    """Execution inputs are missing, ambiguous or cannot fit their stated limits."""


def _object(value, names, label):
    if type(value) is not dict or value.keys() != set(names):
        raise ManifestError(f"{label}: fields must match exactly")
    return value


def _integer(value, label, minimum=0, maximum=MAX_INT):
    if type(value) is not int or not minimum <= value <= maximum:
        raise ManifestError(f"{label}: integer outside admitted range")
    return value


def _identifier(value, label):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", value):
        raise ManifestError(f"{label}: invalid identifier")


def _choice(value, choices, label):
    if not isinstance(value, str) or value not in choices:
        raise ManifestError(f"{label}: unsupported value")


def _digest(value, label):
    if not isinstance(value, str) or not re.fullmatch(r"sha256:[0-9a-f]{64}", value):
        raise ManifestError(f"{label}: invalid sha256 pin")


def _bounded_tree(value):
    pending = [(value, 0)]
    visited = 0
    while pending:
        item, depth = pending.pop()
        visited += 1
        if depth > MAX_DEPTH or visited > MAX_BYTES:
            raise ManifestError("manifest nesting or node bound exceeded")
        if type(item) is dict:
            if any(type(key) is not str for key in item):
                raise ManifestError("manifest keys must be strings")
            pending.extend((child, depth + 1) for child in item.values())
        elif type(item) is list:
            pending.extend((child, depth + 1) for child in item)
        elif type(item) is int:
            _integer(item, "manifest number")
        elif type(item) is str and len(item) > MAX_BYTES:
            raise ManifestError("manifest string exceeds input bound")
        elif item is not None and type(item) not in (str, int):
            raise ManifestError(
                "manifest values must use strings, integers, arrays, objects or null"
            )


def _canonical(value):
    _bounded_tree(value)
    data = json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
    if len(data) > MAX_BYTES:
        raise ManifestError("manifest exceeds 65536 bytes")
    return data


def _cost(tokens, micro_usd_per_million):
    return (tokens * micro_usd_per_million + 999_999) // 1_000_000


def _host_cost(milliseconds, micro_usd_per_hour):
    return (milliseconds * micro_usd_per_hour + 3_599_999) // 3_600_000


def _nominal(profile):
    counts = profile.expected_counts()
    return {
        "model.call": counts["decisions"],
        "world.act": counts["actions"] + counts["messages"],
        "world.view": counts["views"],
        "world.wait": counts["waits"],
        "world.messages": 0,
        "world.rules": 0,
        "mcp": 0,
    }


class ExecutionManifest:
    """Immutable canonical inputs; returned dictionaries are detached copies."""

    def __init__(self, value: dict):
        data = _canonical(value)
        value = json.loads(data)
        _object(value, FIELDS, "manifest")
        if value["schema"] != SCHEMA:
            raise ManifestError("unsupported execution schema")
        _choice(value["mode"], {"fixture", "live"}, "mode")
        _choice(value["role"], {"baseline", "candidate", "calibration", "diagnostic"}, "role")
        for key in ("campaign", "trial"):
            _identifier(value[key], key)
        _integer(value["seed"], "seed")
        try:
            profile = Profile.from_dict(value["profile"])
        except ProfileError as error:
            raise ManifestError(f"profile: {error}") from error
        if value["profile_sha256"] != profile.digest():
            raise ManifestError("profile digest mismatch")
        expected = _object(value["expected_work"], profile.expected_counts(), "expected_work")
        for key, count in profile.expected_counts().items():
            if _integer(expected[key], key) != count:
                raise ManifestError("expected work differs from the profile count oracle")
        pins = _object(value["pins"], PIN_NAMES, "pins")
        cache = _object(
            value["cache_policy"],
            {"agent_vm_start", "host_reuse", "model_prompt_cache"},
            "cache_policy",
        )
        _choice(cache["agent_vm_start"], {"cold", "warm"}, "agent_vm_start")
        _choice(cache["host_reuse"], {"fresh", "verified-clean"}, "host_reuse")
        _choice(cache["model_prompt_cache"], {"disabled", "allowed"}, "model_prompt_cache")
        for key in PIN_NAMES - {"template"}:
            _digest(pins[key], f"pins.{key}")
        if cache["agent_vm_start"] == "warm":
            _digest(pins["template"], "pins.template")
        elif pins["template"] is not None:
            raise ManifestError("cold profile must not claim a template pin")
        model = _object(
            value["model"],
            {
                "provider",
                "name",
                "settings_sha256",
                "input_tokens_per_attempt",
                "output_tokens_per_attempt",
                "input_micro_usd_per_million",
                "output_micro_usd_per_million",
                "host_micro_usd_per_hour",
            },
            "model",
        )
        _identifier(model["provider"], "provider")
        if (
            not isinstance(model["name"], str)
            or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}", model["name"])
            or "://" in model["name"]
        ):
            raise ManifestError("invalid pinned model name")
        _digest(model["settings_sha256"], "model.settings_sha256")
        for key in model.keys() - {"provider", "name", "settings_sha256"}:
            _integer(model[key], f"model.{key}", 1)
        if model["output_tokens_per_attempt"] != profile.max_output_tokens:
            raise ManifestError("model output limit differs from workload profile")
        traffic = _object(
            value["traffic"],
            {"retry_model_calls", "upstream_attempts_per_call", "auxiliary_max"},
            "traffic",
        )
        retries = profile.max_attempts_total - expected["decisions"]
        if _integer(traffic["retry_model_calls"], "retry_model_calls") != retries:
            raise ManifestError("retry allowance differs from profile")
        # The native gateway sends one durable dispatch at most once. Guest
        # invalid-output retries are new logical calls within Profile's cap.
        _integer(traffic["upstream_attempts_per_call"], "upstream_attempts_per_call", 1, 1)
        auxiliary = _object(traffic["auxiliary_max"], AUXILIARY, "auxiliary_max")
        for source in AUXILIARY:
            _object(auxiliary[source], OPS, f"auxiliary_max.{source}")
            for op in OPS:
                _integer(auxiliary[source][op], f"auxiliary_max.{source}.{op}", 0, 100_000)
        if auxiliary["guest_setup"]["model.call"]:
            raise ManifestError("setup model calls unsupported; model dispatch is work-only")
        budget = _object(
            value["budget"],
            {
                "model_attempts",
                "input_tokens",
                "output_tokens",
                "model_micro_usd",
                "host_ms",
                "host_micro_usd",
                "workload_ttl_ms",
                "phase_ms",
            },
            "budget",
        )
        for key in budget.keys() - {"phase_ms"}:
            _integer(budget[key], f"budget.{key}", 1)
        phases = _object(budget["phase_ms"], {"setup", "work", "replay", "retention"}, "phase_ms")
        for key in phases:
            _integer(phases[key], f"phase_ms.{key}", 1, 86_400_000)
        if phases["work"] != profile.active_work_deadline_s * 1000:
            raise ManifestError("work deadline differs from profile")
        logical_calls = profile.max_attempts_total + sum(
            auxiliary[source]["model.call"] for source in AUXILIARY
        )
        if (
            budget["model_attempts"] != logical_calls * traffic["upstream_attempts_per_call"]
            or budget["model_attempts"] > 100_000
        ):
            raise ManifestError(
                "attempt budget must cover exactly workload and auxiliary allocations"
            )
        for kind in ("input", "output"):
            required = budget["model_attempts"] * model[f"{kind}_tokens_per_attempt"]
            if required > budget[f"{kind}_tokens"]:
                raise ManifestError(f"{kind} token budget cannot cover admitted attempts")
        # Per-attempt rounding can exceed rounding once over a campaign. Reserve
        # the sum of each attempt's conservative upper bound, never the lower sum.
        per_attempt_cost = _cost(
            model["input_tokens_per_attempt"], model["input_micro_usd_per_million"]
        ) + _cost(model["output_tokens_per_attempt"], model["output_micro_usd_per_million"])
        if budget["model_micro_usd"] < budget["model_attempts"] * per_attempt_cost:
            raise ManifestError("model spend budget cannot cover admitted attempts")
        if (
            not sum(phases[k] for k in ("setup", "work", "replay"))
            <= budget["workload_ttl_ms"]
            <= budget["host_ms"]
            <= 86_400_000
        ):
            raise ManifestError("phase, workload TTL and host-time allocations do not fit")
        if budget["host_micro_usd"] < _host_cost(
            budget["host_ms"], model["host_micro_usd_per_hour"]
        ):
            raise ManifestError("host spend budget cannot cover host-time allocation")
        retention = _object(
            value["retention"],
            {"reserve_ms", "reserve_micro_usd", "quarantine_owner", "on_exhaustion"},
            "retention",
        )
        _integer(retention["reserve_ms"], "retention.reserve_ms", phases["retention"], 604_800_000)
        _integer(retention["reserve_micro_usd"], "retention.reserve_micro_usd", 1)
        _identifier(retention["quarantine_owner"], "quarantine_owner")
        _choice(retention["on_exhaustion"], {"stop-and-quarantine"}, "on_exhaustion")
        if retention["reserve_micro_usd"] < _host_cost(
            retention["reserve_ms"], model["host_micro_usd_per_hour"]
        ):
            raise ManifestError("retention spend reserve cannot cover reserve time")
        scopes = value["required_observations"]
        if type(scopes) is not list or not 5 <= len(scopes) <= 32:
            raise ManifestError("required observation scopes must contain 5 to 32 entries")
        seen = set()
        nominal = _nominal(profile)
        for scope in scopes:
            _object(
                scope,
                {"origin", "boundary", "op", "min_records", "max_records"},
                "observation scope",
            )
            _choice(scope["origin"], {"host", "guest"}, "observation origin")
            _choice(
                scope["boundary"],
                {"edge-response-sent", "caller-response-consumed", "gateway-upstream-complete"},
                "observation boundary",
            )
            _choice(scope["op"], OPS, "observation op")
            if (scope["origin"] == "guest") != (scope["boundary"] == "caller-response-consumed"):
                raise ManifestError("observation boundary does not match origin")
            key = (scope["origin"], scope["boundary"], scope["op"])
            if key in seen:
                raise ManifestError("duplicate observation scope")
            seen.add(key)
            sources = AUXILIARY if scope["origin"] == "host" else ("guest_setup", "guest_runtime")
            maximum = nominal[scope["op"]] + sum(
                auxiliary[source][scope["op"]] for source in sources
            )
            if scope["op"] == "model.call":
                maximum += retries
            if scope["boundary"] == "gateway-upstream-complete":
                if scope["op"] != "model.call":
                    raise ManifestError("upstream observation requires model.call")
                maximum = budget["model_attempts"]
            if (
                _integer(scope["min_records"], "min_records") != nominal[scope["op"]]
                or _integer(scope["max_records"], "max_records") != maximum
            ):
                raise ManifestError(
                    "observation bounds differ from exact work, retries and auxiliary traffic"
                )
        required = {
            (origin, boundary, op)
            for origin, boundary in (
                ("host", "edge-response-sent"),
                ("guest", "caller-response-consumed"),
            )
            for op in ("model.call", "world.act")
        }
        required.add(("host", "gateway-upstream-complete", "model.call"))
        if not required <= seen:
            raise ManifestError("model/action host/guest E2E and gateway upstream scopes required")
        self._bytes = data

    @classmethod
    def from_dict(cls, value):
        return cls(value)

    def to_dict(self):
        return json.loads(self._bytes)

    def canonical_bytes(self):
        return self._bytes

    def digest(self):
        return "sha256:" + hashlib.sha256(self._bytes).hexdigest()

    def supervisor_budget(self) -> Budget:
        """Convert bounded integer milliseconds to the existing Trial interface."""
        budget = self.to_dict()["budget"]
        phases = budget["phase_ms"]
        return Budget(
            budget["model_attempts"],
            budget["workload_ttl_ms"] / 1000,
            *(phases[key] / 1000 for key in ("setup", "work", "replay", "retention")),
        )


def build_manifest(profile: Profile, **configuration) -> ExecutionManifest:
    """Derive only the profile fields; every execution choice must come from caller."""
    derived = {"schema", "profile", "profile_sha256", "expected_work"}
    if configuration.keys() != FIELDS - derived:
        raise ManifestError("builder execution choices must match exactly")
    return ExecutionManifest(
        configuration
        | {
            "schema": SCHEMA,
            "profile": asdict(profile),
            "profile_sha256": profile.digest(),
            "expected_work": profile.expected_counts(),
        }
    )


def _pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ManifestError("duplicate JSON key")
        result[key] = value
    return result


def _reject_number(_):
    raise ManifestError("manifest numbers must be bounded integers")


def _parse_int(value):
    if len(value.lstrip("-")) > 19:
        raise ManifestError("manifest integer exceeds bound")
    return _integer(int(value), "JSON number")


def load_execution_manifest(path: Path) -> ExecutionManifest:
    with Path(path).open("rb") as source:
        data = source.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise ManifestError("manifest exceeds 65536 bytes")
    try:
        value = json.loads(
            data,
            object_pairs_hook=_pairs,
            parse_int=_parse_int,
            parse_float=_reject_number,
            parse_constant=_reject_number,
        )
    except (UnicodeError, json.JSONDecodeError, RecursionError) as error:
        raise ManifestError("invalid execution JSON") from error
    return ExecutionManifest(value)


@dataclass(frozen=True)
class ModelReservation:
    attempt: int
    call: str
    upstream_attempt: int
    input_tokens: int
    output_tokens: int
    micro_usd: int
    auxiliary: str | None


class ModelAdmission:
    """Conservative, nonrefundable reservations backed by an existing Trial ledger.

    This object is one process's owner, not recovery state. A crash retains Trial's
    claim and requires native recovery; creating another object cannot resume it.
    Every upstream send/retry, including auxiliary traffic, needs one reservation.
    """

    def __init__(self, manifest: ExecutionManifest, trial: Trial):
        self._document = manifest.to_dict()
        self._budget = manifest.supervisor_budget()
        if (
            trial.binding.trial != self._document["trial"]
            or trial.budget != self._budget
            or trial.model_attempts
        ):
            raise ManifestError("trial identity/budget differs or reservations already exist")
        self._digest = trial.bind_execution_manifest(manifest.canonical_bytes())
        self.trial = trial
        self.profile = Profile.from_dict(self._document["profile"])
        self._lock = RLock()
        self._attempts = self._input = self._output = self._spend = self._workload_calls = 0
        self._auxiliary = dict.fromkeys(AUXILIARY, 0)
        self._calls = set()
        self._agents = {}
        self._episodes = {}

    def reserve(
        self,
        *,
        call: str,
        provider: str,
        model: str,
        settings_sha256: str,
        input_tokens: int,
        output_tokens: int,
        agent: int | None = None,
        episode: int | None = None,
        auxiliary: str | None = None,
    ) -> ModelReservation:
        """Reserve validated token upper bounds and durable attempt before a send.

        Token inputs are trusted upper bounds from the execution adapter, not a
        model's claim. Unknown usage consumes its whole reservation; no refunds.
        """
        with self._lock:
            pinned, budget = self._document["model"], self._document["budget"]
            if self.trial.budget != self._budget:
                raise Refused("trial budget changed after admission")
            if (provider, model, settings_sha256) != (
                pinned["provider"],
                pinned["name"],
                pinned["settings_sha256"],
            ):
                raise ManifestError("model identity or settings differ from frozen manifest")
            _integer(input_tokens, "input_tokens", 1, pinned["input_tokens_per_attempt"])
            if _integer(output_tokens, "output_tokens", 1) != pinned["output_tokens_per_attempt"]:
                raise ManifestError("requested output limit differs from frozen manifest")
            _identifier(call, "call")
            if auxiliary is not None:
                _choice(auxiliary, AUXILIARY, "auxiliary")
                if agent is not None or episode is not None:
                    raise ManifestError("auxiliary call cannot claim a workload episode")
            else:
                _integer(agent, "agent", 1, self.profile.agents)
                _integer(episode, "episode", 1, self.profile.episodes)
            if call in self._calls:
                raise Refused("logical call already reserved; upstream retries unsupported")
            if auxiliary is not None:
                if (
                    self._auxiliary[auxiliary]
                    >= self._document["traffic"]["auxiliary_max"][auxiliary]["model.call"]
                ):
                    raise Refused("auxiliary model allocation unavailable")
            else:
                if (
                    self._agents.get(agent, 0) >= self.profile.max_attempts_per_agent
                    or self._episodes.get((agent, episode), 0)
                    >= self.profile.max_attempts_per_episode
                    or self._workload_calls >= self.profile.max_attempts_total
                ):
                    raise Refused("workload model allocation exhausted")
            cost = _cost(input_tokens, pinned["input_micro_usd_per_million"]) + _cost(
                output_tokens, pinned["output_micro_usd_per_million"]
            )
            if (
                self._input + input_tokens > budget["input_tokens"]
                or self._output + output_tokens > budget["output_tokens"]
                or self._spend + cost > budget["model_micro_usd"]
            ):
                raise Refused("model token or spend allocation exhausted")
            if self.trial.model_attempts != self._attempts:
                raise Refused("trial reservations changed outside manifest admission")
            metadata = {
                "manifest_sha256": self._digest,
                "call": call,
                "upstream_attempt": 1,
                "agent": agent,
                "episode": episode,
                "auxiliary": auxiliary,
                "provider": provider,
                "model": model,
                "settings_sha256": settings_sha256,
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "micro_usd": cost,
            }
            attempt = self.trial.reserve_model_attempt(reservation=metadata)
            if attempt != self._attempts + 1:
                self.trial.fail("MANIFEST_ADMISSION_CONFLICT")
                raise Refused("concurrent owner changed trial reservations")
            self._attempts += 1
            self._input += input_tokens
            self._output += output_tokens
            self._spend += cost
            self._calls.add(call)
            if auxiliary is not None:
                self._auxiliary[auxiliary] += 1
            else:
                self._workload_calls += 1
                self._agents[agent] = self._agents.get(agent, 0) + 1
                self._episodes[agent, episode] = self._episodes.get((agent, episode), 0) + 1
            return ModelReservation(attempt, call, 1, input_tokens, output_tokens, cost, auxiliary)
