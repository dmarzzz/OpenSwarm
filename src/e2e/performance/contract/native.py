"""Performance budget requirements at the existing native resolver boundary.

This is a pure adapter, not a product resolver or native admission receipt. The
caller runs the pinned Rust resolver, preserves its complete result, and checks
registered gateway bytes before activation and every restart. The native owner
must bind the checked file to that launch; a journal policy hash alone omits the
ledger call ceiling. Missing renderer fields refuse, including on today's kits.
This check does not verify served-model identity, provider access/cache policy,
world/VM resource admission or deadlines. Those remain separate launch gates.

The four proposed product keys are gateway.max_calls, max_input_tokens,
request_overhead_tokens and media_ceiling_tokens. Their product implementation
belongs after the archive's A9 handoff. No fallback infers these from rate limits.
"""

from __future__ import annotations

from dataclasses import dataclass, field
import hashlib
import json
import math
from pathlib import PurePosixPath
import re

from .execution import ExecutionManifest
from .profile import load_profile
from .recipe import RecipeError, descriptor_bytes

MAX_JSON = 4 << 20
GATEWAY_SPEC_KEYS = {
    "mode", "key_file", "upstream", "rpm", "tpm", "max_output_tokens", "models",
    "record_bodies", "max_calls", "max_input_tokens", "request_overhead_tokens",
    "media_ceiling_tokens",
}
GATEWAY_CONFIG_KEYS = {
    "mode", "key_file", "upstream", "models", "agent", "ledger", "secrets", "peers", "record_bodies",
}
AGENT_CONFIG_KEYS = {
    "rpm", "tpm", "max_output_tokens", "max_input_tokens", "request_overhead_tokens",
    "media_ceiling_tokens",
}
LEDGER_KEYS = {"max_calls"}


class NativeBudgetError(ValueError):
    """Bounded error code; no config values, private paths or request bodies."""


def _fail(code):
    raise NativeBudgetError(code)


def _digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def _pin(value):
    if type(value) is not str or not re.fullmatch(r"sha256:[0-9a-f]{64}", value):
        _fail("INVALID_DIGEST")


def _int(value, low=1, high=2**63 - 1):
    if type(value) is not int or not low <= value <= high:
        _fail("INVALID_INTEGER")
    return value


def _pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            _fail("DUPLICATE_KEY")
        result[key] = value
    return result


def _json(raw):
    if type(raw) is not bytes or not 1 <= len(raw) <= MAX_JSON:
        _fail("JSON_BYTE_LIMIT")
    try:
        value = json.loads(raw, object_pairs_hook=_pairs,
                           parse_constant=lambda _: _fail("NONFINITE_JSON"))
    except (ValueError, UnicodeError, RecursionError):
        _fail("INVALID_JSON")
    pending = [(value, 0)]
    count = 0
    while pending:
        child, depth = pending.pop()
        count += 1
        if depth > 20 or count > 100_000:
            _fail("JSON_STRUCTURE_LIMIT")
        if type(child) is dict:
            pending.extend((v, depth + 1) for v in child.values())
        elif type(child) is list:
            pending.extend((v, depth + 1) for v in child)
        elif type(child) is float and not math.isfinite(child):
            _fail("NONFINITE_JSON")
        elif type(child) is int and not -(2**63) <= child < 2**64:
            _fail("JSON_INTEGER_LIMIT")
    if type(value) is not dict:
        _fail("JSON_OBJECT_REQUIRED")
    return value


def _object(value, allowed, required=()):
    if type(value) is not dict or not set(required) <= value.keys() or not value.keys() <= allowed:
        _fail("MISSING_OR_UNKNOWN_FIELDS")
    return value


def _same(actual, expected):
    # bool must never stand in for an integer in a budget or role identity.
    if (type(actual) is not type(expected)
            or json.dumps(actual, sort_keys=True, separators=(",", ":"))
            != json.dumps(expected, sort_keys=True, separators=(",", ":"))):
        _fail("NATIVE_CONFIGURATION_MISMATCH")


def _path(value):
    if (type(value) is not str or not value.startswith("/") or len(value) > 4096
            or not value.isprintable() or "\\" in value
            or any(p in ("", ".", "..") for p in value.split("/")[1:])):
        _fail("INVALID_PINNED_PATH")
    return str(PurePosixPath(value))


@dataclass(frozen=True)
class GatewayBinding:
    """Trusted descriptor-derived values, supplied without defaults.

    `config_sha256` is the complete registered file's byte digest pinned before
    its first launch, retained durably and reused on every restart. This adapter
    cannot establish file ownership, descriptor authenticity or launch atomicity.
    """

    config_sha256: str
    provider_key_path: str = field(repr=False)
    edge_uid: int
    coordinator_uid: int
    witness_uid: int
    gateway_gid: int

    def __post_init__(self):
        _pin(self.config_sha256)
        _path(self.provider_key_path)
        for value in (self.edge_uid, self.coordinator_uid, self.witness_uid, self.gateway_gid):
            _int(value, 1, 2**32 - 1)
        if len({self.edge_uid, self.coordinator_uid, self.witness_uid}) != 3:
            _fail("NATIVE_ROLE_COLLISION")


@dataclass(frozen=True)
class BudgetReadback:
    """Budget/config consistency only; no native, settings or cleanup acceptance."""

    manifest_sha256: str
    resolved_plan_sha256: str
    gateway_config_sha256: str
    model_attempts: int
    input_tokens_per_attempt: int
    output_tokens_per_attempt: int


@dataclass(frozen=True)
class NativeBudget:
    """Explicit requirements; no default model, prices, endpoint or rate limits.

    Canonical bytes of the actual `swarm benchmark --describe` descriptor must
    match the reviewed fixture and model.settings_sha256. Provenance must separately
    bind the pinned guest workload/image/argv to that descriptor; equality alone
    does not prove which binary ran or which request reached the provider. Rates are
    rolling per-minute ceilings, never per-run or per-episode admission. The pinned
    guest command implements 12/episode, 36/agent and one inflight call. These are
    pinned workload behavior, not host-enforced per-agent security caps. The native
    gateway must enforce the entire trial's durable call and per-request caps.
    """

    manifest: ExecutionManifest = field(repr=False)
    recipe_bytes: bytes = field(repr=False)
    upstream: str
    rpm: int
    tpm: int
    request_overhead_tokens: int
    record_bodies: bool
    guest_binary: str
    command_row: str

    def __post_init__(self):
        if not isinstance(self.manifest, ExecutionManifest):
            _fail("MANIFEST_REQUIRED")
        m = self.manifest.to_dict()
        _same(m["profile"], json.loads(load_profile().canonical_bytes()))
        if type(self.recipe_bytes) is not bytes or not 1 <= len(self.recipe_bytes) <= 65536:
            _fail("RECIPE_BYTE_LIMIT")
        try:
            if descriptor_bytes(self.recipe_bytes) != self.recipe_bytes:
                _fail("RECIPE_CANONICAL_BYTES_REQUIRED")
        except RecipeError:
            _fail("RECIPE_DESCRIPTOR_MISMATCH")
        _same(_digest(self.recipe_bytes), m["model"]["settings_sha256"])
        if m["model"]["provider"] not in ("openai", "upstream"):
            _fail("RESPONSES_PROVIDER_REQUIRED")
        if (type(self.upstream) is not str or not self.upstream.startswith("https://")
                or len(self.upstream) > 2048 or not self.upstream.isascii()
                or any(c.isspace() for c in self.upstream) or any(c in self.upstream for c in "?#@")):
            _fail("EXPLICIT_TLS_UPSTREAM_REQUIRED")
        _int(self.rpm, 36, 2**32 - 1)
        _int(self.tpm, 36 * (m["model"]["input_tokens_per_attempt"] + 128), 2**63 - 1)
        _int(self.request_overhead_tokens, 1, m["model"]["input_tokens_per_attempt"] - 1)
        if type(self.record_bodies) is not bool:
            _fail("EXPLICIT_BODY_POLICY_REQUIRED")
        _path(self.guest_binary)
        if type(self.command_row) is not str or not re.fullmatch(r"[A-Za-z0-9._-]{1,128}", self.command_row):
            _fail("PINNED_COMMAND_ROW_REQUIRED")
        # The present native recipe has no independently attributed auxiliary
        # model sender. Adding one needs a reviewed allocation/identity adapter.
        if any(v["model.call"] for v in m["traffic"]["auxiliary_max"].values()):
            _fail("AUXILIARY_MODEL_BINDING_UNSUPPORTED")
        if m["budget"]["model_attempts"] != 3600:
            _fail("BASELINE_ATTEMPT_ALLOCATION_REQUIRED")

    def required_spec(self):
        """Return required fragments for the Rust resolver, not a resolved spec.

        The caller supplies all other world, VM, phase and resource policy inputs.
        Unsupported keys must be refused by the actual resolver; never delete them
        to make an old kit appear compatible.
        """
        m = self.manifest.to_dict()
        model = m["model"]
        return {
            "agents": {"count": 100, "episodes": 3, "client": "command", "model": model["name"],
                       "command": [self.guest_binary, "benchmark", "{agent}", "100", "{episode}", "{model}"],
                       "command_row": self.command_row, "overrides": []},
            "gateway": {"mode": model["provider"], "upstream": self.upstream, "key_file": None,
                        "models": [model["name"]], "rpm": self.rpm, "tpm": self.tpm,
                        "max_output_tokens": 128, "max_input_tokens": model["input_tokens_per_attempt"],
                        "max_calls": 3600, "request_overhead_tokens": self.request_overhead_tokens,
                        "media_ceiling_tokens": None, "record_bodies": self.record_bodies},
        }

    def verify_resolved(self, raw: bytes) -> str:
        """Check required work/budget fields of a pinned Rust resolver's answer."""
        plan = _json(raw)
        _same(plan.get("schema"), "openswarm.resolved-plan/1")
        _same(plan.get("profile"), "native")
        _same(plan.get("required_vms"), 102)
        _same(plan.get("required_sandboxes"), 102)
        spec = plan.get("spec")
        if type(spec) is not dict or type(spec.get("sandbox")) is not dict:
            _fail("RESOLVED_SPEC_REQUIRED")
        _same(spec["sandbox"].get("kind"), "firecracker")
        needed = self.required_spec()
        for section, fields in needed.items():
            actual = spec.get(section)
            if type(actual) is not dict:
                _fail("RENDERER_FIELDS_REQUIRED")
            if section == "gateway":
                _object(actual, GATEWAY_SPEC_KEYS, fields)
            for key, value in fields.items():
                if key not in actual:
                    _fail("RENDERER_FIELDS_REQUIRED")
                _same(actual[key], value)
        agents = plan.get("agents")
        if type(agents) is not list or len(agents) != 100:
            _fail("RESOLVED_COHORT_REQUIRED")
        command = needed["agents"]["command"]
        for i, agent in enumerate(agents, 1):
            if type(agent) is not dict or type(agent.get("settings")) is not dict:
                _fail("RESOLVED_AGENT_REQUIRED")
            _same(agent.get("short"), f"agent-{i}")
            _same(agent.get("id"), f"local/agent-{i}")
            _same(agent.get("client"), "command")
            settings = agent["settings"]
            for key, expected in {"model": needed["agents"]["model"], "client": "command",
                                  "episodes": "3", "command_row": self.command_row}.items():
                _same(settings.get(key), expected)
            try:
                parsed_command = json.loads(settings.get("command", ""))
            except (ValueError, TypeError, RecursionError):
                _fail("INVALID_RESOLVED_COMMAND")
            _same(parsed_command, command)
        return _digest(raw)

    def verify_gateway(self, raw: bytes, *, resolved_plan: bytes,
                       binding: GatewayBinding) -> BudgetReadback:
        """Validate exact registered bytes; caller binds these bytes to each launch."""
        resolved_digest = self.verify_resolved(resolved_plan)
        if not isinstance(binding, GatewayBinding):
            _fail("NATIVE_BINDING_REQUIRED")
        config = _json(raw)
        _same(_digest(raw), binding.config_sha256)
        expected = self.required_spec()["gateway"]
        _object(config, GATEWAY_CONFIG_KEYS, GATEWAY_CONFIG_KEYS)
        for key in ("mode", "upstream", "models", "record_bodies"):
            _same(config[key], expected[key])
        _same(config["key_file"], binding.provider_key_path)
        _same(config["secrets"], {"policy": "native", "gid": binding.gateway_gid})
        _same(config["peers"], {"profile": "native", "edge_uid": binding.edge_uid,
                              "coordinator_uid": binding.coordinator_uid, "witness_uid": binding.witness_uid})
        agent = _object(config["agent"], AGENT_CONFIG_KEYS, AGENT_CONFIG_KEYS)
        for key in AGENT_CONFIG_KEYS:
            _same(agent[key], expected[key])
        ledger = _object(config["ledger"], LEDGER_KEYS, {"max_calls"})
        _same(ledger["max_calls"], expected["max_calls"])
        m = self.manifest.to_dict()
        return BudgetReadback(self.manifest.digest(), resolved_digest, _digest(raw),
                              m["budget"]["model_attempts"], m["model"]["input_tokens_per_attempt"], 128)
