"""ProgramBench port: the guest-side pieces and the scoring rule, on toy data. No host, no model, no network."""
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE / "native"))
import guest_client  # noqa: E402
import pb_guest  # noqa: E402


def git(cwd, *a):
    return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@localhost", *a], cwd=cwd, check=True,
                          capture_output=True, text=True).stdout


@pytest.fixture
def image(tmp_path):
    """A toy task image: documentation and a reference program that prints its arguments in upper case."""
    ws = tmp_path / "opt/tasks/pb-toy/workspace"
    (ws / "docs").mkdir(parents=True)
    (ws / ".git").mkdir()
    (ws / ".git/HEAD").write_text("ref: refs/heads/main\n")
    (ws / "README.md").write_text("toy: prints its arguments in upper case\n")
    (ws / "docs/usage.md").write_text("usage: toy WORD...\n")
    (ws / "executable").write_text('#!/bin/sh\necho "$@" | tr a-z A-Z\n')
    (ws / "executable").chmod(0o755)
    (tmp_path / "prompt.json").write_text(json.dumps({"system": "SYSTEM WORDS", "task": "## Task context\n\nTASK WORDS\n"}))
    return tmp_path / "opt"


def start(image, work):
    """What coding() does before the first model step."""
    pb_guest.lay_out("pb-toy", work, image)
    git(work, "init", "-q"); git(work, "add", "--all"); git(work, "commit", "-qm", "benchmark base")
    pb_guest.link_reference("pb-toy", work, image)
    return git(work, "rev-parse", "HEAD").strip()


def test_starting_state_and_hand_in(image, tmp_path, monkeypatch):
    work = tmp_path / "repo"
    base = start(image, work)
    assert sorted(p.name for p in work.iterdir()) == [".git", "README.md", "docs", "executable"]
    assert (work / "executable").is_symlink() and git(work, "status", "--porcelain") == ""
    assert subprocess.run(["./executable", "ab"], cwd=work, capture_output=True, text=True).stdout == "AB\n"
    (work / "main.sh").write_text('#!/bin/sh\necho "$@" | tr a-z A-Z\n')
    (work / "compile.sh").write_text("#!/bin/sh\nrm -f executable && cp main.sh executable && chmod +x executable\n")
    (work / "big.bin").write_bytes(b"x" * (pb_guest.BIG + 1))
    (work / "prog").write_bytes(b"\x7fELF" + b"\0" * 64)
    (work / "latin.txt").write_bytes(b"caf\xe9\n")
    (work / "target").mkdir(); (work / "target/out").write_text("build output\n")
    sent = []
    monkeypatch.setattr(guest_client, "submit", lambda text: sent.append(text) or {"ok": True})
    monkeypatch.setattr(guest_client, "BEFORE_ADD", pb_guest.leave_out)
    monkeypatch.setattr(guest_client, "ENCODE", pb_guest.encode)
    guest_client.seal_workspace(work, base)
    assert sent[0].startswith(pb_guest.MAGIC)
    patch = pb_guest.decode(sent[0])
    names = set(git(work, "diff", "--cached", "--name-only", base).split())
    assert names == {"main.sh", "compile.sh", "latin.txt"}  # no reference link, no build output, no large or ELF file
    assert "GIT binary patch" in patch and "diff --git a/main.sh" in patch
    assert pb_guest.decode("plain text") == "plain text"


def test_assignments(image, tmp_path):
    prompt = tmp_path / "prompt.json"
    solo = pb_guest.render("agent-1", "pb-toy", "solo", 1, 1000, root=image, prompt=prompt)
    assert solo["system"] == "SYSTEM WORDS" and solo["description"].startswith("## Task context\n\nTASK WORDS")
    assert "at most 1000 tool calls" in solo["description"] and str(image / "tasks/pb-toy/workspace/executable") in solo["description"]
    assert solo["peers"] == [] and solo["communication"] is False and "Working as a team" not in solo["description"]
    member = pb_guest.render("agent-2", "pb-toy", "comm", 4, 1000, extra="FORM WORDS", root=image, prompt=prompt)
    assert member["peers"] == ["agent-1", "agent-3", "agent-4"] and member["communication"] is True
    assert "merged with git in agent order" in member["description"] and member["description"].endswith("FORM WORDS\n")
    lead = pb_guest.render("agent-5", "pb-toy", "comm", 4, 1000, integrator=True, root=image, prompt=prompt)
    assert lead["integrator"] is True and "the integrator for a team of 4" in lead["description"] and len(lead["peers"]) == 4
    worker = pb_guest.render("agent-1", "pb-toy", "comm", 4, 1000, integrator=True, root=image, prompt=prompt)
    assert worker["integrator"] is False and "assembled by the integrator, agent-5" in worker["description"]
    (image / "tasks/pb-toy/plan.md").write_text("PIECE 1: a.sh\n")
    planned = pb_guest.render("agent-1", "pb-toy", "no-comm", 4, 1000, extra="Plan:\n{plan}", root=image, prompt=prompt)
    assert planned["description"].endswith("Plan:\nPIECE 1: a.sh\n") and planned["communication"] is False
    for bad in (("agent-2", "solo", 1), ("agent-6", "comm", 4)):
        with pytest.raises(RuntimeError):
            pb_guest.render(bad[0], "pb-toy", bad[1], bad[2], 10, integrator=True, root=image, prompt=prompt)
    with pytest.raises(RuntimeError):
        pb_guest.render("agent-1", "pb-../x", "solo", 1, 10, root=image, prompt=prompt)


def test_junit_statuses_follow_the_benchmark_rule():
    xml = """<testsuites><testsuite>
      <testcase classname="eval.tests.t" name="a"/>
      <testcase classname="eval.tests.t" name="b"><failure message="m">x</failure></testcase>
      <testcase classname="eval.tests.t" name="c"><error/></testcase>
      <testcase classname="eval.tests.t" name="d"><skipped/></testcase>
      <testcase classname="eval.tests.t" name="e"><error/><error/></testcase>
      <testcase classname="eval.tests.t" name="f"><error/><failure/></testcase>
      <testcase name="bare"/>
    </testsuite></testsuites>"""
    assert pb_guest.statuses(xml) == {"eval.tests.t.a": "p", "eval.tests.t.b": "f", "eval.tests.t.c": "e", "eval.tests.t.d": "s",
                                      "eval.tests.t.e": "e", "eval.tests.t.f": "x", "bare": "p"}


def make_patch(image, tmp_path, name, files):
    work = tmp_path / name
    base = start(image, work)
    for rel, text in files.items():
        (work / rel).write_text(text)
        (work / rel).chmod(0o755)
    git(work, "add", "--all")
    return git(work, "diff", "--cached", "--binary", base)


COMPILE = "#!/bin/sh\nrm -f executable && cp main.sh executable && chmod +x executable\n"
GOOD = '#!/bin/sh\necho "$@" | tr a-z A-Z\n'


def test_team_merge_leaves_out_a_conflicting_hand_in(image, tmp_path):
    one = make_patch(image, tmp_path, "w1", {"main.sh": GOOD, "compile.sh": COMPILE})
    two = make_patch(image, tmp_path, "w2", {"main.sh": "#!/bin/sh\necho different\n"})
    three = make_patch(image, tmp_path, "w3", {"extra.sh": "#!/bin/sh\n"})
    work = tmp_path / "merged"
    pb_guest.lay_out("pb-toy", work, image)
    rows = pb_guest.merge(work, [one, two, "", three, "not a patch\n"], work)
    assert [r["status"] for r in rows] == ["merged", "conflict", "empty", "merged", "does-not-apply"]
    assert (work / "main.sh").read_text() == GOOD and (work / "extra.sh").exists() and (work / "README.md").exists()


def grade_batch(image, tmp_path, entries, patches):
    """A grading kit on disk: one test branch whose run.sh writes results.xml from what ./executable prints."""
    g = tmp_path / "grade"
    (g / "submissions").mkdir(parents=True)
    for name, text in patches.items():
        (g / "submissions" / name).write_text(pb_guest.encode(text))
    blob = tmp_path / "blob"
    (blob / "eval").mkdir(parents=True)
    (blob / "eval/run.sh").write_text(
        "#!/bin/sh\ncd \"$(dirname \"$0\")/..\"\nif [ \"$(./executable ab)\" = AB ]; then r=''; else r='<failure/>'; fi\n"
        "printf '<testsuites><testsuite><testcase classname=\"eval.tests.t\" name=\"upper\">%s</testcase>"
        "<testcase classname=\"eval.tests.t\" name=\"always\"/></testsuite></testsuites>' \"$r\" > eval/results.xml\n")
    (blob / "secret_source.txt").write_text("original source\n")
    (g / "tests/pb-toy").mkdir(parents=True)
    subprocess.run(["tar", "-czf", str(g / "tests/pb-toy/b1.tar.gz"), "-C", str(blob), "."], check=True)
    (g / f"{pb_guest.PLUGIN}.py").write_text("")
    (g / "index.json").write_text(json.dumps({"entries": [{**e, "task": "pb-toy", "branches": ["b1"]} for e in entries]}))
    return g


def run_grader(image, tmp_path, monkeypatch, g, agent):
    sent = []
    monkeypatch.setattr(guest_client, "submit", lambda text: sent.append(text) or {"ok": True})
    monkeypatch.setattr(pb_guest, "PLUGIN_DIR", str(tmp_path / "plugins"))
    scratch = tmp_path / f"scratch-{agent}"
    scratch.mkdir()
    pb_guest.grade(agent, guest_client, root=image, grade_root=g, work=scratch / "repo")
    return json.loads(pb_guest.decode(sent[0]))


def test_grader_builds_tests_and_reports(image, tmp_path, monkeypatch):
    good = make_patch(image, tmp_path, "g1", {"main.sh": GOOD, "compile.sh": COMPILE})
    wrong = make_patch(image, tmp_path, "g2", {"main.sh": "#!/bin/sh\necho no\n", "compile.sh": COMPILE})
    broken = make_patch(image, tmp_path, "g3", {"main.sh": GOOD, "compile.sh": "#!/bin/sh\nexit 3\n"})
    g = grade_batch(image, tmp_path, [
        {"id": "r-good", "kind": "patches", "patches": ["good.pbz"]}, {"id": "r-wrong", "kind": "patches", "patches": ["wrong.pbz"]},
        {"id": "r-broken", "kind": "patches", "patches": ["broken.pbz"]}, {"id": "r-none", "kind": "patches", "patches": ["none.pbz"]},
        {"id": "reference:pb-toy", "kind": "reference", "patches": []}],
        {"good.pbz": good, "wrong.pbz": wrong, "broken.pbz": broken, "none.pbz": ""})
    out = [run_grader(image, tmp_path, monkeypatch, g, f"agent-{k}") for k in range(1, 7)]
    assert out[0]["error"] is None and out[0]["branches"]["b1"]["tests"] == {"eval.tests.t.upper": "p", "eval.tests.t.always": "p"}
    assert out[1]["error"] is None and out[1]["branches"]["b1"]["tests"]["eval.tests.t.upper"] == "f"
    assert out[2]["error"] == "compile_failed" and out[2]["branches"] == {}
    assert out[3]["error"] == "no_submission"
    assert out[4]["kind"] == "reference" and out[4]["branches"]["b1"]["tests"]["eval.tests.t.upper"] == "p"
    assert out[5]["id"] is None  # a guest beyond the batch has nothing to grade and says so
    assert len(out[0]["executable_sha256"]) == 64 and [s["step"] for s in out[0]["steps"]][:4] == [
        "clear_stale_executable", "seed_git", "compile", "copy_executable"]

    import pb_grade
    monkeypatch.setattr(pb_grade, "DATA", tmp_path / "data")
    (tmp_path / "data/tests").mkdir(parents=True)
    (tmp_path / "data/tests/pb-toy.json").write_text(json.dumps({"branches": {
        "b1": {"ignored": False, "tests": ["eval.tests.t.upper", "eval.tests.t.always", "eval.tests.t.never_reported", "eval.tests.t.flaky"],
               "ignored_tests": [{"name": "eval.tests.t.flaky", "reasons": [{"id": "gold_flaky"}]}]},
        "b2": {"ignored": True, "tests": ["eval.tests.t.x"]}}}))
    full = pb_grade.tally("pb-toy", out[0], out[4])
    assert (full["passed"], full["total"], full["not_reported"]) == (2, 3, 1) and full["calibrated"] == {"passed": 2, "total": 2}
    assert pb_grade.tally("pb-toy", out[1], out[4])["passed"] == 1
    failed = pb_grade.tally("pb-toy", out[2], None)
    assert (failed["passed"], failed["total"], failed["calibrated"]) == (0, 3, None)  # a failed build fails every test


def test_task_layer_keeps_hidden_tests_out_of_the_agents_kit(tmp_path):
    import mkprogrambench
    made = mkprogrambench.write(tmp_path / "agents", None, None)
    text = (tmp_path / "agents/Dockerfile").read_text()
    assert made["role"] == "agents" and len(made["tasks"]) == 5 and "huggingface" not in text and "programbench-grade" not in text
    assert not list((tmp_path / "agents").rglob("*.tar.gz")) and not (tmp_path / "agents/grade").exists()
    assert text.count("sha256sum -c -") == 5 and "ln -s /work/repo /workspace" in text
    args = dict(line.split("=", 1) for line in (tmp_path / "agents/build-args").read_text().split())
    assert all(v.startswith("docker.io/programbench/") and "@sha256:" in v for v in args.values()) and f"ARG {next(iter(args))}" in text
    batch = tmp_path / "batch"
    (batch / "submissions").mkdir(parents=True)
    (batch / "index.json").write_text(json.dumps({"entries": [{"id": "r1", "task": "pb-xq", "kind": "patches", "patches": [], "branches": []}]}))
    graded = mkprogrambench.write(tmp_path / "grade", {"pb-xq"}, batch)
    text = (tmp_path / "grade/Dockerfile").read_text()
    assert graded["role"] == "grade" and graded["grade_entries"] == 1 and text.count("ADD --chmod=0444 --checksum=sha256:") == 11
    assert "pytest-timeout==" in text and (tmp_path / "grade/grade/programbench_pytest_timeout.py").exists()


def test_copy_tree_keeps_content_modes_and_links(tmp_path):
    src = tmp_path / "src"
    (src / "d/e").mkdir(parents=True)
    (src / "d/f.sh").write_text("#!/bin/sh\n"); (src / "d/f.sh").chmod(0o755)
    (src / "d/e/data").write_bytes(b"\0\xff")
    os.symlink("d/f.sh", src / "link"); os.symlink("/nonexistent/x", src / "dangling"); os.symlink("d", src / "dirlink")
    (src / "ro").mkdir(); (src / "ro/x").write_text("x"); (src / "ro").chmod(0o555)
    try:
        pb_guest.copy_tree(src, tmp_path / "dst")
        dst = tmp_path / "dst"
        assert (dst / "d/e/data").read_bytes() == b"\0\xff" and (dst / "d/f.sh").stat().st_mode & 0o777 == 0o755
        assert os.readlink(dst / "link") == "d/f.sh" and os.readlink(dst / "dangling") == "/nonexistent/x"
        assert (dst / "dirlink").is_symlink() and (dst / "ro").stat().st_mode & 0o777 == 0o555 and (dst / "ro/x").read_text() == "x"
    finally:
        (src / "ro").chmod(0o755); (tmp_path / "dst/ro").chmod(0o755)
