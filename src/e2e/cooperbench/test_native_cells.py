"""Run-time assignments and the N-way merge used by the native CooperBench runner."""

import subprocess
import sys
from pathlib import Path

import pytest

import guest_client

sys.path.insert(0, str(Path(__file__).parent / "native"))
import cb  # noqa: E402


@pytest.fixture
def image(tmp_path):
    (tmp_path / "tasks/demo-1/features").mkdir(parents=True)
    (tmp_path / "prompt-pair.txt").write_text((Path(__file__).parent / "native/prompt-pair.txt").read_text())
    for n in range(1, 5):
        (tmp_path / f"tasks/demo-1/features/{n}.md").write_text(f"FEATURE-{n}")
    return tmp_path


def test_each_agent_gets_its_own_feature_and_every_peer(image):
    rows = [guest_client.render_task(f"x-agent-{k}", "demo-1", [3, 1, 4], "comm", image) for k in (1, 2, 3)]
    assert ["FEATURE-3" in rows[0]["description"], "FEATURE-1" in rows[1]["description"], "FEATURE-4" in rows[2]["description"]] == [True] * 3
    assert rows[1]["peers"] == ["agent-1", "agent-3"] and rows[1]["communication"] is True
    assert "merging all 3 branches" in rows[0]["description"] and "FEATURE-1" not in rows[0]["description"]
    assert guest_client.render_task("agent-2", "demo-1", [3, 1], "no-comm", image)["communication"] is False
    assert "2-way merging both branches" in guest_client.render_task("agent-2", "demo-1", [3, 1], "comm", image)["description"]


def test_solo_agent_gets_all_features_and_no_peers(image):
    row = guest_client.render_task("agent-1", "demo-1", [1, 2, 3], "solo", image)
    assert row["description"].startswith("Implement all of the following features")
    assert all(f"Feature {n}:\nFEATURE-{n}" in row["description"] for n in (1, 2, 3)) and row["peers"] == []


@pytest.mark.parametrize("agent,name,features,arm", [
    ("agent-3", "demo-1", [1, 2], "comm"), ("agent-2", "demo-1", [1, 2], "solo"),
    ("agent-1", "../etc", [1], "solo"), ("agent-1", "demo-1", [1, 1], "comm"), ("nobody", "demo-1", [1], "solo"),
])
def test_bad_assignments_are_refused(image, agent, name, features, arm):
    with pytest.raises(RuntimeError):
        guest_client.render_task(agent, name, features, arm, image)


def test_merge_keeps_clean_patches_and_leaves_out_a_conflicting_one(tmp_path):
    base = tmp_path / "base"
    base.mkdir()
    (base / "a.txt").write_text("one\ntwo\nthree\n")
    (base / "b.txt").write_text("x\n")

    def patch(name, path, text):
        work = tmp_path / name
        subprocess.run(["cp", "-R", str(base), str(work)], check=True)
        git = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", "-C", str(work), *a], check=True, capture_output=True, text=True)  # noqa: E731
        git("init", "-q")
        git("add", "--all")
        git("commit", "-qm", "base")
        (work / path).write_text(text)
        git("add", "--all")
        out = tmp_path / f"{name}.patch"
        out.write_text(git("diff", "--cached", "--binary", "HEAD").stdout)
        return out

    patches = [patch("p1", "a.txt", "ONE\ntwo\nthree\n"), patch("p2", "a.txt", "uno\ntwo\nthree\n"),
               patch("p3", "b.txt", "y\n"), tmp_path / "absent.patch"]
    result = cb.merge(base, patches, tmp_path / "merged.patch")
    assert [a["status"] for a in result["agents"]] == ["merged", "conflict", "merged", "missing"]
    merged = (tmp_path / "merged.patch").read_text()
    assert result["status"] == "conflicts" and "+ONE" in merged and "+y" in merged and "uno" not in merged


def test_combine_shares_fetches_and_merges_in_agent_order(tmp_path, monkeypatch):
    """check_combined: this agent's diff is published, peers' drafts are read, and the merge reports who was left out."""
    import subprocess

    import guest_client as g

    source = tmp_path / "source"
    source.mkdir()
    (source / "a.txt").write_text("one\ntwo\nthree\n")
    (source / "b.txt").write_text("b\n")

    def diff_for(edit):  # a patch against the baseline made in a scratch repository
        scratch = tmp_path / f"scratch-{len(list(tmp_path.iterdir()))}"
        g.copy_baseline(source, scratch)
        run = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *a], cwd=scratch, check=True, capture_output=True, text=True)  # noqa: E731
        run("init", "-q")
        run("add", "--all")
        run("commit", "-qm", "base")
        base = run("rev-parse", "HEAD").stdout.strip()
        edit(scratch)
        run("add", "--all")
        return scratch, base, run("diff", "--cached", "--binary", base).stdout

    work, base, _ = diff_for(lambda d: (d / "a.txt").write_text("one\nTWO by agent-1\nthree\n"))
    _, _, clash = diff_for(lambda d: (d / "a.txt").write_text("one\nTWO by agent-2\nthree\n"))
    _, _, clean = diff_for(lambda d: (d / "b.txt").write_text("b\nmore\n"))
    drafts = {"agent-1": [], "agent-2": list(g.patch_chunks(clash)), "agent-3": list(g.patch_chunks(clean)), "agent-4": []}
    revs = {"agent-1": 0, "agent-2": 1, "agent-3": 1, "agent-4": 0}

    def act(body):
        if body["a"] == "share":
            if body["index"] == 0:
                drafts["agent-1"], revs["agent-1"] = [], revs["agent-1"] + 1
            drafts["agent-1"].append(body["text"])
            return {"ok": True}
        return {"ok": True, "text": drafts[body["agent"]][body["index"]]}

    def request(path, body=None):
        if path == "/world/view":
            return {"shared": {a: {"rev": revs[a], "chunks": len(drafts[a]), "bytes": 0} for a in drafts}}
        return act(body)

    monkeypatch.setattr(g, "action", act)
    monkeypatch.setattr(g, "request", request)
    monkeypatch.setattr(g.time, "sleep", lambda s: None)
    out = g.combine("agent-1", sorted(drafts), work, base, source, {}, root=tmp_path / "combined")
    status = {a: r["status"].split(":")[0] for a, r in out["agents"].items()}
    assert status == {"agent-1": "merged", "agent-2": "CONFLICT", "agent-3": "merged", "agent-4": "has not shared any work yet"}
    assert out["agents"]["agent-2"]["files"] == ["a.txt"]
    assert "".join(drafts["agent-1"]).count("TWO by agent-1") == 1
    assert (tmp_path / "combined/a.txt").read_text() == "one\nTWO by agent-1\nthree\n"
    assert (tmp_path / "combined/b.txt").read_text() == "b\nmore\n"


def test_integrator_is_the_extra_highest_numbered_agent(tmp_path):
    import guest_client as g

    task = tmp_path / "tasks" / "demo-1"
    (task / "features").mkdir(parents=True)
    (task / "repo").mkdir()
    for f in (1, 2, 3):
        (task / "features" / f"{f}.md").write_text(f"feature text {f}\n")
    (tmp_path / "prompt-pair.txt").write_text("You are {{ agent_id }} in parallel with another agent.\n{{ feature_description }}\n")
    lead = g.render_task("agent-4", "demo-1", [1, 2, 3], "comm", root=tmp_path, extra="TEAM", integrator=True)
    assert lead["integrator"] and lead["peers"] == ["agent-1", "agent-2", "agent-3"]
    assert "Feature 2 (agent-2):\nfeature text 2" in lead["description"] and "TEAM" in lead["description"]
    worker = g.render_task("agent-2", "demo-1", [1, 2, 3], "comm", root=tmp_path, integrator=True)
    assert worker["peers"] == ["agent-1", "agent-3", "agent-4"] and "feature text 2" in worker["description"]
    assert not worker.get("integrator")
    plain = g.render_task("agent-2", "demo-1", [1, 2, 3], "comm", root=tmp_path)
    assert plain["peers"] == ["agent-1", "agent-3"]


def test_deadline_hands_in_the_workspace_as_it_stands(tmp_path, monkeypatch):
    """After the deadline no tool action starts; edits made before it are handed in."""
    from types import SimpleNamespace

    import guest_client as g

    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    clock, calls, patches = [0.0], [], []

    def provider(path, body):
        calls.append(body)
        clock[0] += 40  # every model step takes 40 seconds
        n = len(calls)
        return {"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [
            {"id": f"c{n}", "function": {"name": "bash", "arguments": '{"command":"printf step%d >> change.txt"}' % n}}]}}]}

    monkeypatch.setattr(g, "request", provider)
    monkeypatch.setattr(g, "submit", patches.append)
    monkeypatch.setattr(g.time, "monotonic", lambda: clock[0])
    args = SimpleNamespace(max_actions=50, model="fixture", max_output_tokens=32, reasoning_effort="medium", deadline=100)
    g.coding(args, {"description": "fixture", "communication": False, "peer": None}, work=tmp_path / "work", source=source)
    assert len(calls) == 3  # steps end at 40, 80 and 120 seconds; the third returns after the deadline
    assert "deadline: 100 seconds" in calls[0]["messages"][0]["content"]
    assert len(patches) == 1 and "+step1step2" in patches[0] and "step3" not in patches[0]


def test_multi_project_jobs_render_and_split(tmp_path, monkeypatch):
    import subprocess
    import sys

    import guest_client as g

    sys.path.insert(0, str(Path(__file__).parent / "native"))
    import cb

    for name in ("alpha-1", "beta-2"):
        task = tmp_path / "tasks" / name
        (task / "features").mkdir(parents=True)
        (task / "repo").mkdir()
        (task / "repo" / "f.txt").write_text(f"{name}\n")
        (task / "features" / "1.md").write_text(f"feature of {name}\n")
    jobs = g.parse_jobs("alpha-1:1;beta-2:1")
    monkeypatch.setattr(g, "TASK_ENV", {})
    member = g.render_jobs("agent-2", jobs, "no-comm", root=tmp_path)
    assert "feature of beta-2" in member["description"] and g.TASK_ENV == {"COOPERBENCH_TASK": "beta-2"}
    monkeypatch.setattr(g, "SHELL_PREFIX", "")
    one = g.render_jobs("agent-1", jobs, "solo", root=tmp_path, stage=tmp_path / "all")
    assert one["prebuilt"] and "feature of alpha-1" in one["description"] and "feature of beta-2" in one["description"]
    assert g.SHELL_PREFIX.startswith("use()")
    work = tmp_path / "all"
    run = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *a], cwd=work, check=True, capture_output=True, text=True).stdout  # noqa: E731
    run("init", "-q")
    run("add", "--all")
    run("commit", "-qm", "base")
    (work / "alpha-1" / "f.txt").write_text("changed a\n")
    (work / "beta-2" / "new.txt").write_text("new b\n")
    run("add", "--all")
    diff = run("diff", "--cached", "HEAD")
    a, b = cb.job_patch(diff, "alpha-1"), cb.job_patch(diff, "beta-2")
    assert "diff --git a/f.txt b/f.txt" in a and "+changed a" in a and "beta" not in a
    assert "diff --git a/new.txt b/new.txt" in b and "+++ b/new.txt" in b and "alpha" not in b
    cell = cb.parse("multi alpha-1:1;beta-2:1 solo deadline=60")
    assert cell["features"] == [1, 2] and cb.jobs_of(cell) == [("alpha-1", [1]), ("beta-2", [1])]


@pytest.mark.parametrize("invalid", ["missing", "malformed", "failed", "incomplete", "not-bool", "none"])
def test_multi_summary_requires_valid_complete_receipts(tmp_path, monkeypatch, invalid):
    import json

    monkeypatch.setattr(cb, "P", tmp_path)
    run = tmp_path / "runs/example"
    run.mkdir(parents=True)
    cell = cb.parse("multi alpha-1:1;beta-2:1 solo")
    (run / "cell.json").write_text(json.dumps({**cell, "agents": 1}))
    (run / "multi.json").write_text('{"passed": [true, false]}')
    for k in (1, 2):
        folder = run / f"grade-{k}"
        folder.mkdir()
        receipt = {"passed": True, "errors": [], "result": {"features": {"1": {"passed": k == 1}}}}
        if k == 2:
            if invalid == "missing":
                continue
            if invalid == "malformed":
                (folder / "receipt.json").write_text('{')
                continue
            if invalid == "failed":
                receipt["passed"] = False
            if invalid == "incomplete":
                receipt["result"]["features"] = {}
            if invalid == "not-bool":
                receipt["result"]["features"]["1"]["passed"] = "false"
        (folder / "receipt.json").write_text(json.dumps(receipt))
    result = cb.summary("example")
    assert result["graded"] is (invalid == "none")
    if invalid == "none":
        assert result["passed"] == [True, False] and result["features_passed"] == 1
    else:
        assert result["grading_errors"] == [2] and "features_passed" not in result


def test_queued_grading_does_not_hold_the_remote_lane(tmp_path, monkeypatch):
    import threading
    from types import SimpleNamespace

    import a6_batch

    started, release = threading.Event(), threading.Event()
    events = []

    def grade(run_id):
        events.append(('grade-start', run_id))
        started.set()
        assert release.wait(3), 'remote teardown must happen before grading drains'
        events.append(('grade-done', run_id))
        return run_id

    def run(cell, lane):
        events.append(('run', cell))
        if cell == 'r2':
            assert started.wait(2)
            assert not release.is_set()
        cb.grade(cell)
        return cell

    def down(argv, **kwargs):
        events.append(('down', None))
        release.set()
        return SimpleNamespace(returncode=0, stdout='gone', stderr='')

    monkeypatch.setattr(cb, 'grade', grade)
    monkeypatch.setattr(cb, 'run', run)
    monkeypatch.setattr(cb, 'sh', down)
    monkeypatch.setattr(cb, 'lane_dir', lambda lane: tmp_path)
    a6_batch.campaign(['r1', 'r2'], 'test')
    assert cb.grade is grade
    assert events.count(('grade-start', 'r1')) == 1
    assert events.count(('grade-start', 'r2')) == 1
    assert events.index(('run', 'r2')) < events.index(('grade-done', 'r1'))
    assert events.index(('down', None)) < events.index(('grade-done', 'r1'))


def test_queued_campaign_releases_lane_on_run_failure(tmp_path, monkeypatch):
    from types import SimpleNamespace

    import a6_batch

    original = cb.grade
    released = []

    def fail(cell, lane):
        raise ValueError('fixture run failure')

    monkeypatch.setattr(cb, 'run', fail)
    monkeypatch.setattr(cb, 'lane_dir', lambda lane: tmp_path)
    monkeypatch.setattr(cb, 'sh', lambda argv, **kwargs: released.append(argv) or SimpleNamespace(returncode=0, stdout='gone', stderr=''))
    with pytest.raises(ValueError, match='fixture run failure'):
        a6_batch.campaign(['r1'], 'test')
    assert cb.grade is original
    assert len(released) == 1 and released[0][1:] == ['down', '--on', 'do']
