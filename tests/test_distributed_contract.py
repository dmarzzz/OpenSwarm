import dataclasses
import hashlib
import json

import pytest

from openswarm.distributed_contract import GameContract, LIMIT, PROTOCOL


def contract_document():
    return {"protocol": PROTOCOL, "game": "test-game",
        "source": {"box": "alpha", "address": "127.0.0.1", "port": 9443,
                   "certificate_sha256": "1" * 64, "source_id": "2" * 64},
        "boxes": [
            {"box": "alpha", "address": "127.0.0.1", "certificate_sha256": "3" * 64,
             "agents": ["alpha/a"], "max_attempts": 1000, "image_sha256": "4" * 64,
             "mock_sha256": "5" * 64},
            {"box": "beta", "address": "127.0.0.1", "certificate_sha256": "6" * 64,
             "agents": ["beta/b"], "max_attempts": 1000, "image_sha256": "4" * 64,
             "mock_sha256": "5" * 64}],
        "world": {"task": "market", "agents": ["alpha/a", "beta/b"], "durationS": 30,
                  "params": {"valueLow": 300, "valueHigh": 300, "costLow": 1, "costHigh": 1}},
        "code_sha256": "7" * 64,
        "model": {"alias": "gpt-6-luna", "policy_sha256": "8" * 64,
                  "max_attempts": 2000, "agent_max_attempts": 1000},
        "runner": {"max_episodes": 2, "episode_seconds": 60, "output_bytes": 8192},
        "liveness": {"probe_interval_seconds": .05, "probe_deadline_seconds": .2,
                     "loss_seconds": 2, "max_lifetime_seconds": 60}}


def test_contract_snapshot_digest_and_box_capabilities_are_immutable():
    document = contract_document()
    contract = GameContract(document)
    assert GameContract.loads(json.dumps(document, indent=2).encode()) == contract
    assert hashlib.sha256(contract.canonical).hexdigest() == contract.digest
    document["boxes"][1]["agents"].append("beta/other")
    contract.document()["world"]["agents"].clear()
    contract.world()["params"]["costLow"] = 999
    assert contract.box("beta").agents == frozenset(["beta/b"])
    assert len(contract.world()["agents"]) == 2
    assert contract.world()["params"]["costLow"] == 1
    assert [grant.replication for grant in contract.grants()] == [False, True]
    with pytest.raises(dataclasses.FrozenInstanceError):
        contract.boxes = ()
    with pytest.raises(dataclasses.FrozenInstanceError):
        contract.box("beta").max_attempts = 0
    with pytest.raises(ValueError, match="not assigned"):
        contract.box("foreign")


@pytest.mark.parametrize("path,value", [
    (("protocol",), "unknown"),
    (("game",), "../escape"),
    (("api_key",), "forbidden-field"),
    (("source", "address"), "example.com"),
    (("source", "address"), "0.0.0.0"),
    (("source", "address"), "127.0.0.2"),
    (("source", "box"), "missing"),
    (("source", "port"), True),
    (("source", "port"), 65536),
    (("source", "source_id"), "short"),
    (("source", "certificate_sha256"), "3" * 64),
    (("boxes", 1, "box"), "alpha"),
    (("boxes", 1, "agents"), ["alpha/a"]),
    (("boxes", 1, "agents"), ["beta/b", "beta/b"]),
    (("boxes", 1, "agents"), []),
    (("boxes", 1, "certificate_sha256"), "3" * 64),
    (("boxes", 1, "image_sha256"), "A" * 64),
    (("boxes", 1, "max_attempts"), 1001),
    (("world", "agents"), ["alpha/a", "beta/missing"]),
    (("world", "agents"), 2),
    (("world", "bundle"), "/tmp/untrusted.py"),
    (("world", "task"), "untrusted"),
    (("world", "teams"), "all"),
    (("model", "alias"), "https://arbitrary-provider"),
    (("model", "agent_max_attempts"), 1001),
    (("runner", "max_episodes"), 101),
    (("liveness", "probe_deadline_seconds"), 2),
    (("liveness", "probe_interval_seconds"), float("inf")),
    (("liveness", "max_lifetime_seconds"), 20),
])
def test_contract_refuses_ambiguous_identity_authority_or_unbounded_policy(path, value):
    document = contract_document()
    target = document
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    with pytest.raises(ValueError):
        GameContract(document)


def test_contract_strict_decoder_and_structure_bounds():
    for raw in (b'{"game":"a","game":"b"}', b'{"number":1e999}', b"[" * 80 + b"]" * 80,
                b" " * (LIMIT + 1)):
        with pytest.raises(ValueError):
            GameContract.loads(raw)
    document = contract_document()
    document["world"]["params"]["extra"] = "x" * LIMIT
    with pytest.raises(ValueError):
        GameContract(document)


def test_contract_hash_binds_budget_image_runner_and_agent_order():
    original = GameContract(contract_document())
    for path, value in [(("boxes", 0, "image_sha256"), "9" * 64),
                        (("model", "agent_max_attempts"), 900),
                        (("runner", "max_episodes"), 3),
                        (("world", "agents"), ["beta/b", "alpha/a"])]:
        document = original.document()
        target = document
        for key in path[:-1]:
            target = target[key]
        target[path[-1]] = value
        assert GameContract(document).digest != original.digest
