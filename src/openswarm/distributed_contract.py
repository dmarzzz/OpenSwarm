"""Immutable operator contract for the experimental two-box, built-in-world seam.

Validation declares assignments and pins; it does not attest a deployment, admit
resources, open a world, or establish a distributed prepare/commit barrier.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import re

from .journal import encode
from .mtls import BoxGrant, _address, _name, _pin
from .replay import _decode, _validate_json
from .runner import Policy
from .sequencer import validate_config

PROTOCOL = "openswarm.two-box-contract.v2"
LIMIT = 65536


def _keys(value, keys):
    if type(value) is not dict or set(value) != set(keys.split()):
        raise ValueError("distributed contract has missing or unknown fields")


def _integer(value, minimum, maximum):
    if type(value) is not int or not minimum <= value <= maximum:
        raise ValueError("distributed contract integer exceeds its bound")
    return value


def _seconds(value, minimum, maximum):
    if type(value) not in {int, float} or not minimum <= value <= maximum:
        raise ValueError("distributed contract deadline exceeds its bound")
    return value


@dataclass(frozen=True, slots=True)
class Box:
    name: str
    address: str
    certificate_sha256: str
    agents: frozenset[str]
    max_attempts: int
    image_sha256: str
    mock_sha256: str


@dataclass(frozen=True, slots=True, init=False)
class GameContract:
    canonical: bytes
    game: str
    source_box: str
    source_address: str
    source_port: int
    source_pin: str
    source_id: str
    boxes: tuple[Box, ...]
    world_canonical: bytes
    probe_interval_seconds: float
    probe_deadline_seconds: float
    loss_seconds: float
    max_lifetime_seconds: float

    def __init__(self, document: dict):
        _validate_json(document, max_nodes=16384, max_text_chars=LIMIT)
        raw = encode(document)
        if len(raw) > LIMIT:
            raise ValueError("distributed contract exceeds its byte bound")
        # Snapshot the input before validating or retaining any nested values.
        data = _decode(raw)
        _keys(data, "protocol game source boxes world code_sha256 model runner liveness")
        if data["protocol"] != PROTOCOL:
            raise ValueError("unknown distributed contract protocol")
        game = _name(data["game"])
        _pin(data["code_sha256"])
        source = data["source"]
        _keys(source, "box address port certificate_sha256 source_id")
        _name(source["box"])
        _address(source["address"])
        _integer(source["port"], 1, 65535)
        _pin(source["certificate_sha256"])
        _pin(source["source_id"])
        if type(data["boxes"]) is not list or len(data["boxes"]) != 2:
            raise ValueError("this contract requires exactly two boxes")
        boxes = []
        for item in data["boxes"]:
            _keys(item, "box address certificate_sha256 agents max_attempts image_sha256 mock_sha256")
            if type(item["agents"]) is not list or not 1 <= len(item["agents"]) <= 1000 \
                    or any(type(agent) is not str for agent in item["agents"]) \
                    or len(set(item["agents"])) != len(item["agents"]):
                raise ValueError("box assignments require explicit unique agents")
            grant = BoxGrant(item["box"], item["certificate_sha256"], item["address"],
                             frozenset(item["agents"]))
            boxes.append(Box(grant.box, grant.peer_address, grant.certificate_sha256, grant.agents,
                _integer(item["max_attempts"], 1, 100000),
                _pin(item["image_sha256"]), _pin(item["mock_sha256"])))
        if len({box.name for box in boxes}) != 2 \
                or len({box.certificate_sha256 for box in boxes} | {source["certificate_sha256"]}) != 3:
            raise ValueError("box identities and all leaf pins must be distinct")
        matches = [box for box in boxes if box.name == source["box"]]
        if len(matches) != 1 or matches[0].address != source["address"]:
            raise ValueError("source must match one declared box address")
        world = data["world"]
        if type(world) is not dict or type(world.get("agents")) is not list:
            raise ValueError("world requires explicit agent assignments")
        # Do not execute or import a caller-selected world. This checks the
        # trusted registry and JSON config without constructing its engine.
        if validate_config(world) != world:
            raise ValueError("world configuration must already be expanded")
        if set(world["agents"]) != set().union(*(box.agents for box in boxes)):
            raise ValueError("world and box agent assignments differ")
        model = data["model"]
        _keys(model, "alias policy_sha256 max_attempts agent_max_attempts")
        if type(model["alias"]) is not str or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}", model["alias"]):
            raise ValueError("model alias must be an explicit bounded local alias")
        _pin(model["policy_sha256"])
        total = _integer(model["max_attempts"], 1, 100000)
        agent_attempts = _integer(model["agent_max_attempts"], 1, total)
        if sum(box.max_attempts for box in boxes) > total \
                or any(agent_attempts > box.max_attempts for box in boxes):
            raise ValueError("fixed box attempt limits exceed the run limit")
        _keys(data["runner"], "max_episodes episode_seconds output_bytes")
        Policy(**data["runner"])
        live = data["liveness"]
        _keys(live, "probe_interval_seconds probe_deadline_seconds loss_seconds max_lifetime_seconds")
        interval = _seconds(live["probe_interval_seconds"], .05, 5)
        deadline = _seconds(live["probe_deadline_seconds"], .05, 5)
        loss = _seconds(live["loss_seconds"], .1, 300)
        lifetime = _seconds(live["max_lifetime_seconds"], .1, 86400)
        if interval + deadline >= loss or loss >= lifetime \
                or world.get("durationS", 600) > lifetime:
            raise ValueError("probe and world bounds must fit the declared loss/lifetime policy")
        values = dict(canonical=raw, game=game, source_box=source["box"],
            source_address=source["address"], source_port=source["port"],
            source_pin=source["certificate_sha256"], source_id=source["source_id"],
            boxes=tuple(boxes), world_canonical=encode(world), probe_interval_seconds=interval,
            probe_deadline_seconds=deadline, loss_seconds=loss, max_lifetime_seconds=lifetime)
        for key, value in values.items():
            object.__setattr__(self, key, value)

    @classmethod
    def loads(cls, raw: bytes):
        if type(raw) is not bytes or len(raw) > LIMIT:
            raise ValueError("distributed contract requires bounded JSON bytes")
        return cls(_decode(raw))

    @property
    def digest(self):
        return hashlib.sha256(self.canonical).hexdigest()

    @property
    def world_digest(self):
        return hashlib.sha256(self.world_canonical).hexdigest()

    def document(self):
        return _decode(self.canonical)

    def world(self):
        return _decode(self.world_canonical)

    def box(self, name):
        for box in self.boxes:
            if box.name == name:
                return box
        raise ValueError("box is not assigned to this game")

    def grants(self):
        """Explicit mTLS client capabilities; only the follower may replicate."""
        return tuple(BoxGrant(box.name, box.certificate_sha256, box.address, box.agents,
                              box.name != self.source_box) for box in self.boxes)
