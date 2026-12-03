"""Hostile replay is constrained separately from transfer/storage correctness."""
import asyncio
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time

import pytest

from openswarm import bounded_replay as bounded
from openswarm.journal import encode
from openswarm.worlds.engine import Engine

LINUX = pytest.mark.skipif(sys.platform != "linux", reason="absolute memory enforcement is Linux-only")


def recording(tmp_path, *, config=None, real=True):
    config = config or {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    root = tmp_path / "recording"
    root.mkdir()
    inputs, events = [], []
    if real:
        engine = Engine(config, on_input=inputs.append, on_event=events.append)
        engine.open(0)
        engine.act(1, "box/a", {"a": "order", "price": 120})
        engine.close(2, "test")
        final = engine.final()
    else:
        inputs = [{"seq": 1, "t": 0, "k": "open"},
                  {"seq": 2, "t": 1, "k": "close", "why": "test"}]
        final = {}
    for name, raw in {
        "arena-config.json": encode(config), "run.json": encode({"runtime": "bounded-test"}),
        "arena-inputs.jsonl": b"".join(map(encode, inputs)),
        "arena-events.jsonl": b"".join(map(encode, events)), "arena-final.json": encode(final),
    }.items():
        (root / name).write_bytes(raw)
    return root, config


def assert_reaped(process):
    assert process.returncode is not None
    assert all(stream.closed for stream in (process.stdin, process.stdout, process.stderr))
    with pytest.raises(ChildProcessError):
        os.waitpid(process.pid, os.WNOHANG)


def substitute_worker(monkeypatch, program):
    """Exercise the parent's real-process failure handling on every platform.

    Only tests substitute child behavior. The production API offers no command,
    module selector, environment or worker-code argument.
    """
    original = subprocess.Popen
    processes = []
    spawned = threading.Event()

    def launch(argv, **kwargs):
        assert argv[:3] == [sys.executable, "-I", "-B"]
        assert argv[3] == str(Path(bounded.__file__).resolve())
        assert argv[4] == "--worker"
        assert kwargs["cwd"] == "/"
        assert set(kwargs["env"]) == {"PATH", "LANG", "MallocNanoZone"}
        assert kwargs["close_fds"] and kwargs["start_new_session"]
        assert len(kwargs["pass_fds"]) == 1
        process = original([sys.executable, "-I", "-B", "-c", program], **kwargs)
        processes.append(process)
        spawned.set()
        return process

    monkeypatch.setattr(bounded.subprocess, "Popen", launch)
    return processes, spawned


@LINUX
def test_real_worker_replays_exactly_with_enforced_limits(tmp_path):
    root, config = recording(tmp_path)
    result = bounded.verify(root, config)
    assert result["ok"] and result["inputs"] == 3
    assert result["events"] > 0
    assert len(encode(result)) <= bounded.OUTPUT_BYTES
    assert "scores" not in result and "final" not in result
    assert result["limits"] == {"RLIMIT_AS": [512 << 20] * 2, "RLIMIT_CPU": [3, 3],
                                "RLIMIT_FSIZE": [0, 0], "RLIMIT_NOFILE": [32, 32],
                                "RLIMIT_CORE": [0, 0]}
    for name in bounded.FILES:
        raw = (root / name).read_bytes()
        assert result["files"][name] == {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}


@pytest.mark.skipif(sys.platform == "linux", reason="this checks explicit non-Linux refusal")
def test_real_worker_refuses_unsupported_memory_enforcement(tmp_path, monkeypatch):
    root, config = recording(tmp_path)
    original, processes = subprocess.Popen, []

    def launch(*args, **kwargs):
        process = original(*args, **kwargs)
        processes.append(process)
        return process

    monkeypatch.setattr(bounded.subprocess, "Popen", launch)
    with pytest.raises(bounded.VerificationError, match="unsupported resource enforcement"):
        bounded.verify(root, config)
    assert len(processes) == 1
    assert_reaped(processes[0])


@pytest.mark.parametrize("change", ["foreign", "noncanonical", "billion-agents", "symlink", "fifo"])
def test_bad_config_refuses_before_worker_or_engine(tmp_path, monkeypatch, change):
    root, config = recording(tmp_path)
    path = root / "arena-config.json"
    if change == "foreign":
        path.write_bytes(encode({**config, "seed": "other"}))
    elif change == "noncanonical":
        path.write_text(json.dumps(config, indent=2))
    elif change == "billion-agents":
        config = {**config, "agents": 10**9}
        path.write_bytes(encode(config))
    else:
        path.unlink()
        if change == "symlink":
            path.symlink_to(root / "run.json")
        else:
            os.mkfifo(path)

    def forbidden(*args, **kwargs):
        pytest.fail("unsafe config reached subprocess launch")

    monkeypatch.setattr(bounded.subprocess, "Popen", forbidden)
    with pytest.raises((ValueError, OSError)):
        bounded.verify(root, config)


@pytest.mark.parametrize("timeout", [0, -1, 31, float("inf"), float("nan"), True])
def test_deadline_requires_a_finite_bounded_number(tmp_path, timeout):
    root, config = recording(tmp_path)
    with pytest.raises(ValueError, match="timeout"):
        bounded.verify(root, config, timeout=timeout)


@pytest.mark.parametrize("stream", ["stdout", "stderr"])
def test_real_noisy_child_is_bounded_killed_and_reaped(tmp_path, monkeypatch, stream):
    root, config = recording(tmp_path)
    processes, _ = substitute_worker(monkeypatch,
        f"import os,time; os.write({1 if stream == 'stdout' else 2}, b'x'*100000); time.sleep(60)")
    with pytest.raises(bounded.VerificationError, match="output exceeded"):
        bounded.verify(root, config)
    assert_reaped(processes[0])


def test_real_hung_child_deadline_kills_and_reaps(tmp_path, monkeypatch):
    root, config = recording(tmp_path)
    processes, _ = substitute_worker(monkeypatch, "import time; time.sleep(60)")
    started = time.monotonic()
    with pytest.raises(TimeoutError):
        bounded.verify(root, config, timeout=.15)
    assert time.monotonic() - started < 3
    assert_reaped(processes[0])


def test_real_child_cleanup_on_parent_baseexception(tmp_path, monkeypatch):
    root, config = recording(tmp_path)
    processes, _ = substitute_worker(monkeypatch, "import time; time.sleep(60)")

    def interrupt(*args):
        raise KeyboardInterrupt

    monkeypatch.setattr(bounded, "_exchange", interrupt)
    with pytest.raises(KeyboardInterrupt):
        bounded.verify(root, config)
    assert_reaped(processes[0])


async def test_async_cancellation_reaps_real_child_and_drains_thread(tmp_path, monkeypatch):
    root, config = recording(tmp_path)
    processes, spawned = substitute_worker(monkeypatch, "import time; time.sleep(60)")
    task = asyncio.create_task(bounded.verify_async(root, config))
    assert await asyncio.to_thread(spawned.wait, 3)
    task.cancel()
    await asyncio.sleep(0)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await asyncio.wait_for(task, 3)
    assert_reaped(processes[0])


@pytest.mark.parametrize("mutation", ["huge-time", "boolean-time", "horizon", "score", "event"])
@LINUX
def test_real_worker_refuses_timestamps_or_forged_replay(tmp_path, mutation):
    root, config = recording(tmp_path)
    if mutation in {"huge-time", "boolean-time", "horizon"}:
        path = root / "arena-inputs.jsonl"
        records = [json.loads(line) for line in path.read_bytes().splitlines()]
        records[-1]["t"] = {"huge-time": 10**100, "boolean-time": True,
                            "horizon": 70_001}[mutation]
        path.write_bytes(b"".join(map(encode, records)))
    elif mutation == "score":
        path = root / "arena-final.json"
        final = json.loads(path.read_bytes())
        final["scores"]["box/a"] += 1
        path.write_bytes(encode(final))
    else:
        with (root / "arena-events.jsonl").open("ab") as output:
            output.write(encode({"extra": True}))
    with pytest.raises(bounded.VerificationError):
        bounded.verify(root, config)


@pytest.mark.parametrize("config", [
    {"task": "sites", "agents": ["box/a"], "durationS": 10, "params": {"sites": 10**9}},
    {"task": "market", "agents": ["box/a"], "durationS": 10,
     "params": {"unitsPerAgent": 10**9}},
    # Rng.below(n) cannot draw n>2**64: this exercises CPU-bound nontermination
    # in fixed built-in setup without allocating an unbounded result list.
    {"task": "sites", "agents": ["box/a"], "durationS": 10,
     "params": {"rateHigh": 10**100, "changeEveryS": .001}},
])
@LINUX
def test_real_hostile_builtin_params_are_killed_within_limits(tmp_path, monkeypatch, config):
    root, config = recording(tmp_path, config=config, real=False)
    original, processes = subprocess.Popen, []

    def launch(*args, **kwargs):
        process = original(*args, **kwargs)
        processes.append(process)
        return process

    monkeypatch.setattr(bounded.subprocess, "Popen", launch)
    started = time.monotonic()
    with pytest.raises((bounded.VerificationError, TimeoutError)):
        bounded.verify(root, config)
    assert time.monotonic() - started < 12
    assert_reaped(processes[0])


def test_expected_shape_is_not_silently_rewritten(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "teams": "all", "durationS": 10}
    raw, horizon = bounded._expected(config)
    assert raw == encode(config)
    assert json.loads(raw)["teams"] == "all"
    assert horizon == 70_000
