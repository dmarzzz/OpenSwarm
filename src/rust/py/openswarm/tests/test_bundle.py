"""World bundles: the canonical digest, strict parsing, the directory checks, and `--bundle` end to end over stdio."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest
from openswarm import bundle
from openswarm.host import resolve
from openswarm.testing import FakeEngine, Program

FIXTURE = Path(__file__).parent / "bundles" / "pingpong"
# sha256 over the canonical bytes of tests/bundles/pingpong/bundle.json (its bytes are already canonical, so this is
# also sha256 of the file). Re-pin it only when the fixture changes on purpose.
FIXTURE_DIGEST = "2cdd83fe936473c6350de9ec0b27e58d0cfb934e8e9612a2cd46ef5f52b1582f"
# the same tiny document swarm-init's `bundle_digest_is_canonical_and_strict` test hashes: key order and spacing do
# not matter, content does
TINY = b'{"name":"w","entry":"m:C","v":1}'
TINY_DIGEST = "bc7cbe76c4adbda30cfc3710e7e7d84fe265acf923a21aa50d87061b00597057"
HELLO = {"op": "hello", "api": 1, "config": {"agents": 2, "seed": 1, "durationS": 10}}


def doc(**over: object) -> dict:
    d = json.loads(FIXTURE.joinpath("bundle.json").read_bytes())
    d.update(over)
    return d


def write(dir_: Path, document: dict | bytes) -> Path:
    dir_.mkdir(parents=True, exist_ok=True)
    raw = document if isinstance(document, bytes) else bundle.canonical(document)
    (dir_ / "bundle.json").write_bytes(raw)
    return dir_


# --- the digest -------------------------------------------------------------------------------------------------------
def test_fixture_digest_is_pinned():
    raw = FIXTURE.joinpath("bundle.json").read_bytes()
    assert bundle.canonical(json.loads(raw)) == raw, "the fixture is stored canonically"
    assert bundle.bundle_digest(raw) == FIXTURE_DIGEST
    assert bundle.parse_bundle(raw).digest == FIXTURE_DIGEST


def test_digest_is_over_canonical_bytes():
    assert bundle.bundle_digest(TINY) == TINY_DIGEST
    assert bundle.bundle_digest(b'{ "v" : 1, "entry":"m:C", "name":"w" }\n') == TINY_DIGEST
    assert bundle.bundle_digest(b'{"name":"w","entry":"m:D","v":1}') != TINY_DIGEST
    assert bundle.canonical({"k": "é", "f": 1.5, "n": [1, 2.0, -3]}) == b'{"f":1.5,"k":"\\u00e9","n":[1,2.0,-3]}'


@pytest.mark.parametrize(
    ("raw", "why"),
    [
        (b'{"name":"w","name":"x"}', 'duplicate key "name"'),
        (b"[1]", "not a JSON object"),
        (b'{"a":1} {}', "not JSON"),
        (b'{"a":NaN}', "non-finite"),
        (b'{"a":1e999}', "out of range"),
        (b'{"a":' + str(2**64).encode() + b"}", "out of range"),
        (b'{"a":-' + str(2**63 + 1).encode() + b"}", "out of range"),
        (b'{"a":' + b"[" * 65 + b"1" + b"]" * 65 + b"}", "nesting over 64"),
        (b" " * (bundle.MAX_BUNDLE_JSON + 1), "over 1048576"),
        (b'{"a":"\xff"}', "not UTF-8"),
    ],
)
def test_strict_parse_refuses(raw: bytes, why: str):
    with pytest.raises(bundle.BundleError, match=why):
        bundle.bundle_digest(raw)


def test_integers_span_i64_and_u64_like_the_rust_visitor():
    for n in (-(2**63), 2**63, 2**64 - 1):
        assert len(bundle.bundle_digest(b'{"a":' + str(n).encode() + b"}")) == 64


def test_depth_64_is_allowed():
    raw = b'{"a":' + b"[" * 63 + b"1" + b"]" * 63 + b"}"
    assert len(bundle.bundle_digest(raw)) == 64


# --- the document -----------------------------------------------------------------------------------------------------
def test_parse_bundle_reads_the_fixture():
    b = bundle.parse_bundle(FIXTURE.joinpath("bundle.json").read_bytes())
    assert (b.name, b.entry, b.module, b.cls_name) == ("pingpong", "main:PingPong", "main", "PingPong")
    assert list(b.files) == ["main.py"]


@pytest.mark.parametrize(
    ("over", "why"),
    [
        ({"extra": 1}, "exactly the keys schema, manifest, files"),
        ({"schema": "openswarm.world-bundle.v2"}, "unknown bundle schema"),
        ({"manifest": {"name": "pingpong", "entry": "main:PingPong", "api": 1, "x": 0}}, "exactly the keys name"),
        ({"manifest": {"name": "pingpong", "entry": "main:PingPong", "api": 2}}, "api-2 manifest has"),
        ({"manifest": {"name": "pingpong", "entry": "main:PingPong", "api": True}}, "api must be 1"),
        ({"manifest": {"name": "pingpong", "entry": "main:PingPong", "api": 1.0}}, "api must be 1"),
        ({"manifest": {"name": "Pingpong", "entry": "main:PingPong", "api": 1}}, "manifest name is"),
        ({"manifest": {"name": "pingpong", "entry": "main/PingPong", "api": 1}}, "entry is \\[A-Za-z0-9"),
        ({"manifest": {"name": "pingpong", "entry": "main.sub:PingPong", "api": 1}}, "entry is module:Class"),
        ({"manifest": {"name": "pingpong", "entry": "other:PingPong", "api": 1}}, "other.py is not among"),
        ({"files": {}}, "files is an object of 1 to 32"),
        ({"files": {"main.py": "", "sub/x.py": ""}}, "flat"),
        ({"files": {"main.py": "x = 1\x00"}}, "without NUL"),
        ({"files": {"main.py": "#" * (bundle.MAX_FILE + 1)}}, "at most 65536 bytes"),
    ],
)
def test_parse_bundle_refuses(over: dict, why: str):
    with pytest.raises(bundle.BundleError, match=why):
        bundle.parse_bundle(bundle.canonical(doc(**over)))


# --- the directory ----------------------------------------------------------------------------------------------------
def test_entry_must_match_the_document_exactly(tmp_path: Path):
    d = write(tmp_path / "b", doc())
    for entry in ("main:Pingpong", "main:PingPong.", "x:PingPong", "main.PingPong"):
        with pytest.raises(bundle.BundleError, match="is not the bundle's 'main:PingPong'"):
            bundle.load_world(d, entry)
    for entry in ("main:PingPong ", "main:PingPong!", "", "m" * 65):  # outside the guest's own entry alphabet
        with pytest.raises(bundle.BundleError, match=r"^entry is \[A-Za-z0-9:._-\]\{1,64\}$"):
            bundle.load_world(d, entry)


def test_symlink_escape_is_refused(tmp_path: Path):
    d = write(tmp_path / "b", doc())
    outside = tmp_path / "outside.py"
    outside.write_text("x = 1\n")
    os.symlink(outside, d / "helper.py")
    with pytest.raises(bundle.BundleError, match="helper.py is a symlink leaving the bundle directory"):
        bundle.load_world(d, "main:PingPong")


def test_entry_file_outside_the_directory_is_refused(tmp_path: Path):
    d = write(tmp_path / "b", doc())
    real = tmp_path / "elsewhere" / "main.py"
    real.parent.mkdir()
    real.write_text(doc()["files"]["main.py"])
    os.symlink(real, d / "main.py")
    with pytest.raises(bundle.BundleError, match="symlink leaving|not a regular file|resolves outside"):
        bundle.load_world(d, "main:PingPong")


def test_disk_copy_must_equal_the_document(tmp_path: Path):
    d = write(tmp_path / "b", doc())
    (d / "main.py").write_text("class PingPong: pass\n")
    with pytest.raises(bundle.BundleError, match="main.py on disk differs from the bundle document"):
        bundle.load_world(d, "main:PingPong")


def test_bundle_dir_symlink_is_refused(tmp_path: Path):
    d = write(tmp_path / "b", doc())
    link = tmp_path / "link"
    os.symlink(d, link)
    with pytest.raises(bundle.BundleError, match="is not a directory"):
        bundle.load_world(link, "main:PingPong")


# --- end to end -------------------------------------------------------------------------------------------------------
def bundle_argv(d: Path) -> list[str]:
    return ["--bundle", str(d), "--entry", "main:PingPong"]


def test_bundle_world_plays_over_stdio():
    with Program(bundle_argv(FIXTURE)) as prog:
        hello = prog.handle(dict(HELLO, id=1))
        assert hello["ok"] and hello["result"]["name"] == "pingpong"
        assert prog.handle({"id": 2, "op": "setup", "t": 0})["ok"]
        ans = prog.handle({"id": 3, "op": "act", "t": 5, "agent": "agent-1", "action": "ping", "body": {"x": 4}})
        assert ans == {
            "id": 3,
            "ok": True,
            "result": {"accepted": True, "out": {"pong": 4, "pongs": 1}},
            "effects": [
                {"emit": {"actor": "agent-1", "kind": "task.pong", "data": {"x": 4}, "wake": [["agent-1", "mine"]]}}
            ],
        }
        assert prog.handle({"id": 4, "op": "scores"})["result"] == {"agent-1": 1, "agent-2": 0}
        assert prog.close() == 0


def test_bundle_world_matches_in_process():
    cls = bundle.load_world(FIXTURE, "main:PingPong")
    config = {"agents": 3, "seed": 2, "durationS": 20}
    with Program(bundle_argv(FIXTURE)) as prog:
        over_stdio = FakeEngine(prog, config).play("greedy")
    assert over_stdio == FakeEngine(cls, config).play("greedy")


def host(*argv: str) -> subprocess.CompletedProcess[str]:
    cmd = [sys.executable, "-IB", "-m", "openswarm.host", *argv]
    return subprocess.run(cmd, capture_output=True, text=True, timeout=30, input="")


def test_world_flag_runs_a_built_in():
    with Program("echo") as prog:
        assert prog.handle(dict(HELLO, id=1))["result"]["name"] == "echo"
        assert prog.close() == 0
    r = host("--world", "nowhere")
    assert r.returncode == 2 and r.stdout == "" and "--world takes a built-in name (" in r.stderr


@pytest.mark.parametrize(
    "argv",
    [
        [],
        ["--world"],
        ["--world", "echo", "extra"],
        ["--bundle", str(FIXTURE)],
        ["--bundle", str(FIXTURE), "--entry"],
        ["--bundle", str(FIXTURE), "--bundle", "main:PingPong"],
        ["--entry", "main:PingPong"],
        ["--nope", "echo"],
        ["echo", "market"],
    ],
)
def test_other_argv_exits_2_with_one_line(argv: list[str]):
    r = host(*argv)
    assert r.returncode == 2 and r.stdout == ""
    assert r.stderr.count("\n") == 1 and r.stderr.startswith("openswarm.host: ")


def test_entry_mismatch_is_refused_at_start(tmp_path: Path):
    r = host("--bundle", str(FIXTURE), "--entry", "main:Other")
    assert r.returncode == 2 and r.stdout == ""
    assert r.stderr.strip() == "openswarm.host: BundleError: entry 'main:Other' is not the bundle's 'main:PingPong'"
    d = write(tmp_path / "b", doc(extra=1))
    r = host("--bundle", str(d), "--entry", "main:PingPong")
    assert r.returncode == 2 and "exactly the keys schema, manifest, files" in r.stderr


def test_resolve_names_the_usage_for_bad_argv():
    with pytest.raises(ValueError, match=r"^usage: python -m openswarm.host --world NAME \| --bundle DIR --entry"):
        resolve(["--bundle"])
    assert resolve(["--world", "echo"]) is resolve(["echo"])
