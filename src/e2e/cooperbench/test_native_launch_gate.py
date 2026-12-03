"""Exercise mint serialization and evidence preservation with trusted local fixture CLIs."""
import concurrent.futures
import fcntl
import json
import multiprocessing
import os
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import cb  # noqa: E402


FIXTURE_CLI = r'''
import hashlib, json, os, re, signal, subprocess, time
from pathlib import Path
lane = Path.cwd()
options = json.loads((lane / 'fixture.json').read_text())
root = Path(os.environ['OPENSWARM_STATE_DIR'])

def stop(signum, frame):
    (lane / 'cleanup-started').touch()
    if options.get('hold_cleanup'):
        while not (lane / 'permit-exit').exists():
            time.sleep(0.02)
    (lane / 'cleanup-ended').touch()
    raise SystemExit(130)

signal.signal(signal.SIGTERM, stop)
(lane / 'spawned').write_text(str(os.getpid()))
if options.get('refuse'):
    raise SystemExit(7)
time.sleep(options.get('delay', 0))
rid = 'r' + time.strftime('%m%d-%H%M%S')
name = re.sub(r'[^A-Za-z0-9_-]', '-', lane.name)[:40] or 'project'
records = root / 'projects' / (name + '-' + hashlib.sha256(str(lane).encode()).hexdigest()[:16]) / 'runs'
records.mkdir(parents=True, exist_ok=True)
identity = subprocess.run(['ps', '-p', str(os.getpid()), '-o', 'lstart=', '-o', 'command='],
                          capture_output=True, text=True, env=dict(os.environ, TZ='UTC0', LC_ALL='C')).stdout.strip()
record = {'id': rid, 'pid': os.getpid(), 'pid_identity_tz': 'UTC0',
          'pid_identity': 'wrong identity' if options.get('wrong_identity') else identity,
          'spec': str(lane / 'openswarm.toml')}
temporary = records / 'mint.tmp'
temporary.write_text(json.dumps(record))
temporary.rename(records / (rid + '.json'))
if options.get('collision'):
    other = root / 'projects/old-controller/runs'
    other.mkdir(parents=True)
    (other / (rid + '.json')).write_text(json.dumps({'id': rid, 'pid': 12345}))
(lane / 'minted').write_text(rid)
while not (lane.parent / 'finish').exists():
    time.sleep(0.02)
(lane / 'ended').touch()
'''


@pytest.fixture
def project(tmp_path, monkeypatch):
    monkeypatch.setattr(cb, "P", tmp_path)
    monkeypatch.setenv("OPENSWARM_STATE_DIR", str(tmp_path / "native-state"))
    executable = tmp_path / "fixture-cli"
    executable.write_text(f"#!{sys.executable}\n" + FIXTURE_CLI)
    executable.chmod(0o700)
    return tmp_path, executable


def lane_at(project, name, **options):
    lane = project / name
    lane.mkdir()
    (lane / "openswarm.toml").write_text("fixture only\n")
    (lane / "fixture.json").write_text(json.dumps(options))
    return lane


def wait_for(predicate, seconds=8):
    deadline = time.monotonic() + seconds
    while not predicate():
        assert time.monotonic() < deadline, "fixture did not reach its observable state"
        time.sleep(0.02)


def launch_worker(project, executable, lane, state=None):
    """A fresh interpreter shares only files and the native-style lock."""
    cb.P = Path(project)
    os.environ["OPENSWARM_STATE_DIR"] = state or str(cb.P / "native-state")
    with (Path(lane) / "controller.log").open("w") as log:
        result = cb.launch_attempt([executable, "run", "--on", "do", "--ttl", "6h", "--rekit"],
                                   cwd=Path(lane), stdout=log, mint_timeout_s=5)
    (Path(lane) / "controller-result").write_text(str(result))


def test_processes_get_distinct_ids_and_execute_concurrently(project):
    root, executable = project
    lanes = [lane_at(root, "first", delay=0.35), lane_at(root, "second", delay=0.05)]
    context = multiprocessing.get_context("spawn")
    workers = [context.Process(target=launch_worker, args=(str(root), str(executable), str(lane))) for lane in lanes]
    try:
        for worker in workers:
            worker.start()
        wait_for(lambda: all((lane / "minted").exists() for lane in lanes))
        ids = [(lane / "minted").read_text() for lane in lanes]
        assert len(set(ids)) == 2
        # Both native children are still executing: the gate did not serialize whole runs.
        assert not any((lane / "ended").exists() for lane in lanes)
    finally:
        (root / "finish").touch()
        for worker in workers:
            worker.join(8)
            if worker.is_alive():
                worker.terminate()
                worker.join(3)
    assert [worker.exitcode for worker in workers] == [0, 0]
    assert [(lane / "controller-result").read_text() for lane in lanes] == ["0", "0"]


def test_mismatched_record_timeout_holds_gate_through_native_cleanup(project):
    root, executable = project
    lane = lane_at(root, "slow", wrong_identity=True, hold_cleanup=True)
    with concurrent.futures.ThreadPoolExecutor(1) as pool, (lane / "controller.log").open("w") as log:
        future = pool.submit(cb.launch_attempt, [str(executable), "run", "--on", "do"],
                             cwd=lane, stdout=log, mint_timeout_s=0.3)
        try:
            wait_for(lambda: (lane / "cleanup-started").exists())
            with (root / "native-state/projects/cb-launch.lock").open("a") as lock:
                with pytest.raises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            assert not future.done() and not (lane / "cleanup-ended").exists()
        finally:
            (lane / "permit-exit").touch()
        with pytest.raises(TimeoutError, match="matching run record"):
            future.result(timeout=4)
    assert (lane / "cleanup-ended").exists()
    with (root / "native-state/projects/cb-launch.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)


def test_pre_mint_exit_does_not_leave_gate_locked(project):
    root, executable = project
    lane = lane_at(root, "refused", refuse=True)
    with (lane / "controller.log").open("w") as log:
        assert cb.launch_attempt([str(executable), "run", "--on", "do"], cwd=lane, stdout=log) == 7
    assert not (lane / "minted").exists()
    with (root / "native-state/projects/cb-launch.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)


def test_collision_from_old_controller_stops_only_new_child(project):
    root, executable = project
    lane = lane_at(root, "new", collision=True)
    with (lane / "controller.log").open("w") as log:
        with pytest.raises(FileExistsError, match="native run ID collision"):
            cb.launch_attempt([str(executable), "run", "--on", "do"], cwd=lane, stdout=log)
    assert (lane / "cleanup-ended").exists()
    prior = list((root / "native-state/projects/old-controller/runs").glob("*.json"))
    assert len(prior) == 1 and json.loads(prior[0].read_text())["pid"] == 12345


def setup_cell(root, monkeypatch):
    monkeypatch.setattr(cb, "P", root)
    (root / "bin").mkdir()
    (root / "bin/tasks.json").write_text(json.dumps({"client_python": "/usr/bin/python3",
                                                   "tasks": {"demo-1": {"features": [1]}}}))
    (root / "bin/slim").write_text("fixture-pin\n")
    monkeypatch.setattr(cb, "grade", lambda _: "fixture grade")
    return cb.parse("demo-1 1 solo tag=fixture output_tokens=65536")


def completed_attempt(argv, *, cwd, stdout):
    run = cwd / "runs/r1114-220000"
    run.mkdir(parents=True)
    (run / "evidence").write_text("new evidence")
    stdout.write('{"run_id": "r1114-220000", "accepted": true}\n')
    return 0


def test_export_collision_preserves_both_trees(tmp_path, monkeypatch):
    cell = setup_cell(tmp_path, monkeypatch)
    target = tmp_path / "runs/r1114-220000"
    target.mkdir(parents=True)
    (target / "evidence").write_text("original evidence")
    monkeypatch.setattr(cb, "launch_attempt", completed_attempt)
    with pytest.raises(FileExistsError, match="both evidence trees preserved"):
        cb.run(cell, "lane")
    assert (target / "evidence").read_text() == "original evidence"
    assert (tmp_path / "lanes/lane/runs/r1114-220000/evidence").read_text() == "new evidence"
    assert not (target / "r1114-220000").exists()


def test_registration_failure_retries_through_gate_and_keeps_host_recovery(tmp_path, monkeypatch):
    cell = setup_cell(tmp_path, monkeypatch)
    launches, downs = [], []

    def attempt(argv, *, cwd, stdout):
        launches.append(argv)
        if len(launches) == 1:
            stdout.write("execute (3600 s)\nregistration-failed\n")
            return 1
        return completed_attempt(argv, cwd=cwd, stdout=stdout)

    monkeypatch.setattr(cb, "launch_attempt", attempt)
    monkeypatch.setattr(cb.time, "sleep", lambda _: None)
    monkeypatch.setattr(cb, "sh", lambda argv, **_: downs.append(argv) or SimpleNamespace(returncode=0))
    assert cb.run(cell, "lane") == "r1114-220000"
    assert len(launches) == 2 and len(downs) == 1
    assert launches[0][1:] == ["run", "--on", "do", "--ttl", "6h", "--rekit"]
    assert downs[0][1:] == ["down", "--on", "do"]
    metadata = json.loads((tmp_path / "runs/r1114-220000/cell.json").read_text())
    assert metadata["output_tokens"] == 65536


def test_project_folders_share_one_gate(project):
    """Two CB_PROJECT folders on one state directory: their lanes still get distinct IDs (and lease names)."""
    root, executable = project
    lanes = []
    for k in range(2):
        folder = root / f"project-{k}"
        folder.mkdir()
        lanes.append((folder, lane_at(folder, f"lane{k}")))
    context = multiprocessing.get_context("spawn")
    state = str(root / "native-state")
    workers = [context.Process(target=launch_worker, args=(str(folder), str(executable), str(lane), state))
               for folder, lane in lanes]
    try:
        for worker in workers:
            worker.start()
        wait_for(lambda: all((lane / "minted").exists() for _, lane in lanes))
        assert len({(lane / "minted").read_text() for _, lane in lanes}) == 2
    finally:
        for folder, _ in lanes:
            (folder / "finish").touch()
        for worker in workers:
            worker.join(8)
            if worker.is_alive():
                worker.terminate()
                worker.join(3)
    assert [worker.exitcode for worker in workers] == [0, 0]
