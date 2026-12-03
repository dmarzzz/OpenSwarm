"""The planner/guest data contract, including the same malformed corpus exercised in Rust."""

from __future__ import annotations

import json
from copy import deepcopy
from pathlib import Path

import pytest
from openswarm import bundle
from openswarm.params import builtin_schema, validate_schema_params, validate_world_params, world_defaults
from openswarm.testing import FakeEngine, Program
from openswarm.world import Eng
from openswarm.worlds import BUILTIN, Escrow

CASES = json.loads(Path(__file__).with_name("params_cases.json").read_text())
WORLDS = Path(__file__).resolve().parents[4] / "worlds"


@pytest.mark.parametrize("case", CASES, ids=lambda c: c["name"])
def test_shared_parameter_corpus(case):
    requested = deepcopy(case["requested"])
    before = deepcopy(requested)
    args = (requested, case["agents"])

    def validate():
        if "world" in case:
            return validate_world_params(case["world"], *args)
        return validate_schema_params(case["schema"], *args)

    if case["valid"]:
        effective = validate()
        if "effective" in case:
            assert effective == case["effective"]
    else:
        with pytest.raises(ValueError, match="world.params"):
            validate()
    assert requested == before


@pytest.mark.parametrize("name", sorted(BUILTIN))
def test_catalog_matches_every_builtin_implementation(name):
    cls = BUILTIN[name]
    schema = builtin_schema(name)
    defaults = validate_world_params(name, {}, 4)
    assert {key: defaults[key] for key in cls.defaults} == cls.defaults
    assert world_defaults(name) == (cls.budget, cls.channels)
    # Construction validates again before setup, without injecting optional display defaults.
    world = cls(Eng({"agents": 4}, cls.name))
    assert world.p == cls.defaults
    assert world.effective_params == defaults
    schema["params"].clear()
    assert validate_world_params(name, {}, 4) == defaults


def test_presence_sensitive_friction_is_preserved():
    absent = FakeEngine(Escrow, {"agents": 2, "durationS": 10})
    explicit = FakeEngine(Escrow, {"agents": 2, "durationS": 10, "params": {"finality": "first"}})
    assert absent.host.world.effective_params == explicit.host.world.effective_params
    assert absent.host.world.fr.on is False
    assert explicit.host.world.fr.on is True
    assert "finality" not in absent.host.world.p


def test_unknown_key_suggests_correction_and_nonfinite_refuses():
    with pytest.raises(ValueError, match="priceMx: unknown parameter; did you mean 'priceMax'"):
        validate_world_params("market", {"priceMx": 20}, 2)
    for value in (float("nan"), float("inf"), -(10**1000)):
        with pytest.raises(ValueError, match="world.params.factor"):
            validate_world_params("commons", {"factor": value}, 2)


@pytest.mark.parametrize("directory", ["mapnet", "allocator", "pixels", "spinup"])
def test_typed_catalog_bundle_matches_historical_game(directory, tmp_path):
    from test_lab_worlds import SMALL, comparable, world_class

    raw = bundle.pack_directory(WORLDS / directory / "world")
    parsed = bundle.parse_bundle(raw)
    assert parsed.manifest["api"] == 2
    assert parsed.name == directory
    assert parsed.manifest == json.loads((WORLDS / directory / "world/manifest.json").read_text())
    (tmp_path / "bundle.json").write_bytes(raw)
    in_process = FakeEngine(world_class(directory), SMALL[directory])
    in_process.play("greedy")
    with Program(["--bundle", str(tmp_path), "--entry", parsed.entry]) as prog:
        guest = FakeEngine(prog, SMALL[directory])
        guest.play("greedy")
        assert comparable(guest) == comparable(in_process)


def test_pack_never_imports_and_guest_revalidates_before_setup(tmp_path):
    source = tmp_path / "source"
    source.mkdir()
    sentinel = tmp_path / "setup-called"
    imported = tmp_path / "module-imported"
    (source / "task.py").write_text(
        "from pathlib import Path\nfrom openswarm.world import World\n"
        f"Path({str(imported)!r}).write_text('imported')\n"
        "class Counter(World):\n"
        "    name = 'counter'\n    defaults = {'count': 2}\n"
        f"    def setup(self): Path({str(sentinel)!r}).write_text('setup')\n"
    )
    manifest = {
        "name": "counter",
        "entry": "task:Counter",
        "api": 2,
        "params": {"count": {"type": "int", "default": 2, "min": 1, "max": 5}},
    }
    (source / "manifest.json").write_text(json.dumps(manifest))
    raw = bundle.pack_directory(source)
    assert not sentinel.exists() and not imported.exists()
    guest_dir = tmp_path / "guest"
    guest_dir.mkdir()
    (guest_dir / "bundle.json").write_bytes(raw)
    with Program(["--bundle", str(guest_dir), "--entry", "task:Counter"]) as prog:
        answer = prog.handle({"op": "hello", "api": 1, "config": {"agents": 2, "params": {"count": 6}}})
        assert answer["ok"] is False and "world.params.count" in answer["error"]
    assert not sentinel.exists()
    with Program(["--bundle", str(guest_dir), "--entry", "task:Counter"]) as prog:
        answer = prog.handle({"op": "hello", "api": 1, "config": {"agents": 2, "params": {"count": 3}}})
        assert answer["ok"] is True
        assert prog.handle({"op": "setup"})["ok"] is True
    assert sentinel.read_text() == "setup"
    changed = deepcopy(manifest)
    changed["params"]["count"]["default"] = 3
    (source / "manifest.json").write_text(json.dumps(changed))
    newer = bundle.pack_directory(source)
    assert bundle.bundle_digest(newer) != bundle.bundle_digest(raw)
    (guest_dir / "bundle.json").write_bytes(newer)
    with Program(["--bundle", str(guest_dir), "--entry", "task:Counter"]) as prog:
        answer = prog.handle({"op": "hello", "api": 1, "config": {"agents": 2}})
        assert answer["ok"] is False and "implementation default differs" in answer["error"]


def test_pack_requires_typed_sidecar_and_refuses_links(tmp_path):
    (tmp_path / "task.py").write_text("raise AssertionError('packing must not import')\n")
    with pytest.raises(bundle.BundleError, match="require manifest.json"):
        bundle.pack_directory(tmp_path)
    (tmp_path / "manifest.json").symlink_to(tmp_path / "task.py")
    with pytest.raises(bundle.BundleError, match="plain regular"):
        bundle.pack_directory(tmp_path)


@pytest.mark.parametrize("mutation", ["missing_name", "extra_field", "bad_entry", "unsigned_bound"])
def test_manifest_envelope_is_shared_by_sidecar_and_bundle(mutation):
    manifest = {
        "name": "counter",
        "entry": "task:Counter",
        "api": 2,
        "params": {"count": {"type": "int", "default": 2, "min": 1, "max": 5}},
    }
    if mutation == "missing_name":
        del manifest["name"]
    elif mutation == "extra_field":
        manifest["future"] = True
    elif mutation == "bad_entry":
        manifest["entry"] = "task.sub:Counter"
    else:
        manifest["params"]["count"]["max"] = 2**63
    with pytest.raises(bundle.BundleError):
        bundle.validate_manifest(manifest)
    with pytest.raises(bundle.BundleError):
        bundle.parse_bundle(
            bundle.canonical(
                {"schema": bundle.SCHEMA, "manifest": manifest, "files": {"task.py": "class Counter: pass\n"}}
            )
        )
