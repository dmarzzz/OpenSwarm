"""Pure Responses/finite-Echo decoder; no capture, archive adapter or acceptance authority.

This independent Python implementation consumes the same raw-byte corpus as the Rust
guest/gateway library. Normalized bodies cannot prove duplicate-key rejection. An
interrupted transport is never presented as complete JSON or an empty upstream body.
"""

from __future__ import annotations

import hashlib
import json
import math
from dataclasses import dataclass
from enum import Enum
from typing import Generic, TypeVar

DECODER = "openswarm.responses-decoder/1"
MAX_RESPONSE_BYTES = 1024 * 1024
MAX_DECISION_BYTES = 4096
RESPONSE_DEPTH = 8
DECISION_DEPTH = 3
MAX_NUMBER_BYTES = 128
MAX_EXPONENT = 100


class Reason(str, Enum):
    CONFIGURATION = "configuration"
    TRANSPORT = "transport"
    NO_BODY = "no-body"
    REFUSED = "refused"
    INCOMPLETE = "incomplete"
    OUTPUTS = "outputs"
    MODEL = "model"
    JSON = "json"
    SIZE = "size"
    DEPTH = "depth"
    SCHEMA = "schema"
    DUPLICATE = "duplicate"


class DecodeError(ValueError):
    """Only a bounded reason is retained; provider content never enters this exception."""

    def __init__(self, reason: Reason):
        self.reason = reason
        super().__init__(reason.value)


@dataclass(frozen=True)
class Pins:
    requested_model: str
    served_model: str
    max_decision_bytes: int


@dataclass(frozen=True)
class Decision:
    order: tuple[int, ...]

    def canonical_bytes(self) -> bytes:
        return json.dumps({"order": self.order}, separators=(",", ":")).encode("ascii")

    def sha256(self) -> str:
        """Canonical decision SHA-256, not a raw-body digest."""
        return hashlib.sha256(self.canonical_bytes()).hexdigest()


def _fail(reason):
    raise DecodeError(reason) from None


def _number_bounds(text: str):
    """Bound ASCII numeric lexemes before either runtime converts them; skip strings."""
    at, in_string, escape = 0, False, False
    while at < len(text):
        char = text[at]
        if in_string:
            if escape:
                escape = False
            elif char == "\\":
                escape = True
            elif char == '"':
                in_string = False
        elif char == '"':
            in_string = True
        elif char in "-0123456789":
            start = at
            while at < len(text) and text[at] in "0123456789+-.eE":
                at += 1
            token = text[start:at]
            if len(token) > MAX_NUMBER_BYTES:
                _fail(Reason.JSON)
            exponent_at = next((i for i, c in enumerate(token) if c in "eE"), None)
            if exponent_at is not None:
                exponent = token[exponent_at + 1:]
                digits = exponent[1:] if exponent.startswith(("+", "-")) else exponent
                if not digits or any(c not in "0123456789" for c in digits):
                    _fail(Reason.JSON)
                # The token bound makes this conversion small, even with leading zeros.
                if int(digits) > MAX_EXPONENT:
                    _fail(Reason.JSON)
            continue
        at += 1


def _strict(raw: bytes, max_bytes: int, max_depth: int):
    if len(raw) > max_bytes:
        _fail(Reason.SIZE)
    try:
        text = raw.decode("utf-8")
    except UnicodeError:
        _fail(Reason.JSON)
    depth, in_string, escape = 0, False, False
    for char in text:
        if in_string:
            if escape:
                escape = False
            elif char == "\\":
                escape = True
            elif char == '"':
                in_string = False
        elif char == '"':
            in_string = True
        elif char in "{[":
            depth += 1
            if depth > max_depth:
                _fail(Reason.DEPTH)
        elif char in "}]":
            depth = max(0, depth - 1)
    _number_bounds(text)

    duplicate = False

    def pairs(items):
        nonlocal duplicate
        value = {}
        for key, item in items:
            unicode_strings(key)
            unicode_strings(item)
            if key in value:
                duplicate = True
            value[key] = item
        return value

    def finite(value):
        value = float(value)
        if not math.isfinite(value):
            raise ValueError("nonfinite")
        return value

    def integer(value):
        # serde_json represents -0 and integers outside i64/u64 as floating point.
        # They cannot satisfy the strict decision integer contract.
        if value == "-0" or len(value) > 20:
            return finite(value)
        number = int(value)
        return number if -(2**63) <= number < 2**64 else finite(value)

    def invalid_constant(_value):
        raise ValueError("nonfinite")

    def unicode_strings(value):
        if isinstance(value, str):
            value.encode("utf-8")  # Reject unpaired JSON surrogate escapes, as serde_json does.
        elif isinstance(value, list):
            for item in value:
                unicode_strings(item)
        elif isinstance(value, dict):
            for key, item in value.items():
                unicode_strings(key)
                unicode_strings(item)

    try:
        value = json.loads(text, object_pairs_hook=pairs, parse_int=integer,
                           parse_float=finite, parse_constant=invalid_constant)
        unicode_strings(value)
    except (ValueError, UnicodeError, RecursionError, OverflowError):
        _fail(Reason.JSON)
    if duplicate:
        _fail(Reason.DUPLICATE)
    return value


def decode(*, outcome: str, status: int | None, body: bytes | None,
           requested_model: str, pins: Pins) -> Decision:
    """Decode explicit no-body/transport/complete HTTP outcomes under independent pins.

    Precedence matches the Rust module: config, requested model, transport/status,
    byte/UTF-8/depth/numeric-bound/JSON/duplicate checks, then envelope and decision
    semantics. Numeric bounds fail as json before conversion or duplicate-key checks.
    Configuration/transport reasons are not A14 output verdicts; adapters must retain
    capture completeness separately. A successful result establishes no request identity.
    """
    response = _response(outcome=outcome, status=status, body=body,
                         requested_model=requested_model, pins=pins)
    return _output(response, pins)


def _response(*, outcome, status, body, requested_model, pins):
    def model_pin(value):
        return (isinstance(value, str) and 0 < len(value.encode("utf-8")) <= 128
                and not any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in value))

    try:
        valid_pins = (isinstance(pins, Pins) and model_pin(pins.requested_model)
                      and model_pin(pins.served_model)
                      and type(pins.max_decision_bytes) is int
                      and 1 <= pins.max_decision_bytes <= MAX_DECISION_BYTES)
    except UnicodeError:
        valid_pins = False
    if not valid_pins:
        _fail(Reason.CONFIGURATION)
    if requested_model != pins.requested_model:
        _fail(Reason.MODEL)
    if outcome in ("no-body", "transport"):
        if body is not None or status is not None:
            _fail(Reason.CONFIGURATION)
        _fail(Reason.NO_BODY if outcome == "no-body" else Reason.TRANSPORT)
    if (outcome != "complete" or type(status) is not int or not 100 <= status <= 599
            or type(body) is not bytes):
        _fail(Reason.CONFIGURATION)
    if not 200 <= status < 300:
        _fail(Reason.REFUSED)
    if not body:
        _fail(Reason.NO_BODY)
    response = _strict(body, MAX_RESPONSE_BYTES, RESPONSE_DEPTH)
    if not isinstance(response, dict):
        _fail(Reason.SCHEMA)
    if response.get("model") != pins.served_model:
        _fail(Reason.MODEL)
    if response.get("status") != "completed":
        _fail(Reason.INCOMPLETE)
    return response


def _output(response, pins):
    output = response.get("output")
    if not isinstance(output, list):
        _fail(Reason.OUTPUTS)
    text = None
    for entry in output:
        if not isinstance(entry, dict):
            _fail(Reason.OUTPUTS)
        if entry.get("type") == "reasoning":
            continue
        if entry.get("type") != "message" or not isinstance(entry.get("content"), list):
            _fail(Reason.OUTPUTS)
        for part in entry["content"]:
            if not isinstance(part, dict):
                _fail(Reason.OUTPUTS)
            if part.get("type") == "refusal":
                _fail(Reason.REFUSED)
            if (part.get("type") != "output_text" or not isinstance(part.get("text"), str)
                    or text is not None):
                _fail(Reason.OUTPUTS)
            text = part["text"]
    if text is None:
        _fail(Reason.OUTPUTS)
    value = _strict(text.encode("utf-8"), pins.max_decision_bytes, DECISION_DEPTH)
    if not isinstance(value, dict) or set(value) != {"order"}:
        _fail(Reason.SCHEMA)
    order = value["order"]
    if (not isinstance(order, list) or len(order) != 10
            or any(type(n) is not int for n in order) or sorted(order) != list(range(10))):
        _fail(Reason.SCHEMA)
    return Decision(tuple(order))


ECHO_PROFILE = "openswarm.echo-model-profile/1"
MAX_SAFE_REASONING_TOKENS = 2**53 - 1


class FieldState(str, Enum):
    VALUE = "value"
    MISSING = "missing"
    INVALID = "invalid"
    UNAVAILABLE = "unavailable"


class ServedTier(str, Enum):
    DEFAULT = "default"
    AUTO = "auto"
    PRIORITY = "priority"
    FLEX = "flex"
    SCALE = "scale"


class ReasoningEffort(str, Enum):
    NONE = "none"
    MINIMAL = "minimal"
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    XHIGH = "xhigh"


class ProfileVerdict(str, Enum):
    MATCH = "match"
    MISMATCH = "mismatch"
    UNAVAILABLE = "unavailable"


class ProfileReason(str, Enum):
    MODEL_PROFILE = "model-profile"


T = TypeVar("T")


@dataclass(frozen=True)
class Observed(Generic[T]):
    """Only a value state carries a typed value; no unknown provider text is retained."""

    state: FieldState
    value: T | None = None


@dataclass(frozen=True)
class EchoProfileObservation:
    """An in-memory observation, not an A14 record or proof of trusted capture."""

    verdict: ProfileVerdict
    reason: Reason | ProfileReason | None
    served_tier: Observed[ServedTier]
    reasoning_tokens: Observed[int]
    effort_echo: Observed[ReasoningEffort]


def observe_echo_profile(*, outcome: str, status: int | None, body: bytes | None,
                         requested_model: str, pins: Pins) -> EchoProfileObservation:
    """Observe the shared response stage independently of later output interpretation.

    HTTP/configuration/transport/envelope failures make every field unavailable,
    preserving the shared decoder's precedence. Completed content refusals and bad
    decisions can still have matching or mismatching profiles. Complete raw bytes
    must precede any body normalization, redaction or discard.
    """
    try:
        response = _response(outcome=outcome, status=status, body=body,
                             requested_model=requested_model, pins=pins)
    except DecodeError as error:
        return EchoProfileObservation(
            ProfileVerdict.UNAVAILABLE, error.reason,
            Observed(FieldState.UNAVAILABLE), Observed(FieldState.UNAVAILABLE),
            Observed(FieldState.UNAVAILABLE))
    return _echo_profile(response)


def _enum_field(container, key, enum):
    if key not in container:
        return Observed(FieldState.MISSING)
    value = container[key]
    if type(value) is str:
        try:
            return Observed(FieldState.VALUE, enum(value))
        except ValueError:
            pass
    return Observed(FieldState.INVALID)


def _reasoning_count(value):
    # Missing ancestors mean no count was supplied. Supplied non-object ancestors
    # are invalid, including null; neither case can silently become numeric zero.
    for key in ("usage", "output_tokens_details", "reasoning_tokens"):
        if key not in value:
            return Observed(FieldState.MISSING)
        value = value[key]
        if key != "reasoning_tokens" and type(value) is not dict:
            return Observed(FieldState.INVALID)
    if type(value) is int and 0 <= value <= MAX_SAFE_REASONING_TOKENS:
        return Observed(FieldState.VALUE, value)
    return Observed(FieldState.INVALID)


def _echo_profile(value) -> EchoProfileObservation:
    tier = _enum_field(value, "service_tier", ServedTier)
    count = _reasoning_count(value)
    reasoning = value.get("reasoning")
    effort = (Observed(FieldState.MISSING) if reasoning is None else
              _enum_field(reasoning, "effort", ReasoningEffort) if type(reasoning) is dict else
              Observed(FieldState.INVALID))
    matches = (tier == Observed(FieldState.VALUE, ServedTier.DEFAULT)
               and count == Observed(FieldState.VALUE, 0)
               and effort in (Observed(FieldState.MISSING),
                              Observed(FieldState.VALUE, ReasoningEffort.NONE)))
    return EchoProfileObservation(
        ProfileVerdict.MATCH if matches else ProfileVerdict.MISMATCH,
        None if matches else ProfileReason.MODEL_PROFILE, tier, count, effort)


class EchoProfileError(ValueError):
    """Terminal fixed-profile mismatch; not an A14 decode/1 reason."""

    def __init__(self):
        super().__init__("model-profile")


def check_echo_profile(body: bytes):
    """Check actual tier/count and optional effort echo using bounded raw parsing.

    This does not prove the request recipe or native capture identity. Normalized
    archive bodies can establish values only, not original raw-byte conformance.
    """
    value = _strict(body, MAX_RESPONSE_BYTES, RESPONSE_DEPTH)
    _check_echo_profile(value)


def _check_echo_profile(value):
    if type(value) is not dict or _echo_profile(value).verdict != ProfileVerdict.MATCH:
        raise EchoProfileError()


def decode_echo(**kwargs) -> Decision:
    """Same strict envelope, then fixed profile before permutation/retry classification."""
    response = _response(**kwargs)
    _check_echo_profile(response)
    return _output(response, kwargs["pins"])
