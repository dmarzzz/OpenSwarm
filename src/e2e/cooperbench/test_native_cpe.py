"""CodeProjectEval port: what enters the agent's workspace, the packed hand-in, and the reading of pytest's output."""
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE / "native")]

import guest_client  # noqa: E402


def project(root: Path) -> Path:
    repo = root / "demo"
    for rel, text in {
        "config.json": json.dumps({"PRD": "docs/PRD.md", "UML": ["docs/UML.md", "docs/UML_pyreverse.md"],
                                   "architecture_design": "docs/arch.md", "dependencies": "requirements.txt",
                                   "source_code": "demo", "unit_tests": "unit_tests", "check_tests": "check_tests",
                                   "usage_examples": "", "required_files": ["requirements.txt"],
                                   "setup_shell_script": "setup.sh"}),
        "docs/PRD.md": "prd", "docs/UML.md": "uml", "docs/UML_pyreverse.md": "uml2", "docs/arch.md": "arch",
        "requirements.txt": "pytest\n", "setup.sh": "pip install -r requirements.txt\n",
        "demo/__init__.py": "SECRET = 1\n", "demo/data.txt": "data", "demo/migrations/0001.py": "M = 1\n",
        "unit_tests/test_hidden.py": "def test_x(): pass\n", "unit_tests/fixture.txt": "hidden data",
        "check_tests/test_seen.py": "def test_y(): pass\n",
    }.items():
        (repo / rel).parent.mkdir(parents=True, exist_ok=True)
        (repo / rel).write_text(text)
    return repo


def test_workspace_has_no_reference_source_and_no_hidden_tests(tmp_path, monkeypatch):
    import mkcpe
    repo = project(tmp_path)
    monkeypatch.setitem(mkcpe.OVERRIDES, "demo", ["demo/migrations/*.py"])
    out = tmp_path / "ws"
    mkcpe.build_workspace(repo, json.loads((repo / "config.json").read_text()), out)
    got = sorted(str(p.relative_to(out)) for p in out.rglob("*") if p.is_file())
    assert got == ["check_tests/test_seen.py", "config.json", "demo/data.txt", "demo/migrations/0001.py", "docs/PRD.md",
                   "docs/UML.md", "docs/UML_pyreverse.md", "docs/arch.md", "requirements.txt", "setup.sh"]


def test_packed_hand_in_round_trips(tmp_path):
    import cb
    text = "diff --git a/x.py b/x.py\n" + "+line\n" * 5000
    sealed = tmp_path / "agent-1.patch"
    sealed.write_text(guest_client.packed(text))
    assert len(sealed.read_bytes()) < len(text) // 10
    assert cb.unpacked(sealed, tmp_path / "plain/agent-1.patch").read_text() == text
    sealed.write_text(text)  # a plain hand-in passes through unchanged
    assert cb.unpacked(sealed, tmp_path / "plain2/agent-1.patch").read_text() == text


def test_reads_the_last_pytest_summary_and_counts_like_the_benchmark(tmp_path):
    import cpe_grade
    (tmp_path / "unit_tests").mkdir()
    (tmp_path / "unit_tests/test_a.py").write_text("def test_1(): pass\ndef test_2(): pass\n    def test_3(self): pass\n")
    out = ("collected 2 items\n==== 9 passed in 1.00s ====\nprinted by a test with -s\n"
           "\x1b[31m==== 1 failed, 1 passed, 3 warnings in 0.52s ====\x1b[0m\nCPE_EXIT=1\n")
    info = cpe_grade.parse(out, tmp_path)
    assert (info["passed"], info["failed"], info["collected"], info["source_count"], info["total"]) == (1, 1, 2, 3, 3)
    assert cpe_grade.parse("no tests ran", tmp_path)["summary_found"] is False


def test_time_snapshots_fire_once_per_interval(tmp_path):
    class Args:
        snapshot_seconds = 60
    (tmp_path / ".git").mkdir()  # a recording meter keeps test scratch out of the workspace's git exclude list
    meter = guest_client.Meter(Args(), tmp_path, None)
    assert meter.record and not meter.keep and not meter.due()
    meter.started -= 61
    assert meter.due() and not meter.due()
    meter.started -= 130  # two intervals passed between steps: one snapshot, next due at the following boundary
    assert meter.due() and not meter.due()


PLAN = {
    "pkg/__init__.py": "from .api import run\nfrom .core import Engine\n",
    "pkg/api.py": "from .core import Engine\nfrom . import util\n\ndef run(): ...\ndef stop(): ...\n",
    "pkg/core.py": "from pkg.util import clamp\n\nclass Engine:\n    def a(self): ...\n    def b(self): ...\n    def c(self): ...\n",
    "pkg/util.py": "import os\n\ndef clamp(x): ...\n",
    "pkg/io/__init__.py": "",
    "pkg/io/reader.py": "from ..util import clamp\nfrom .writer import Writer\n\ndef read(): ...\n",
    "pkg/io/writer.py": "class Writer:\n    def write(self): ...\n",
    "pkg/cli.py": "import pkg.api\n\ndef main(): ...\n",
}


def test_import_edges_and_owners_are_deterministic_and_cover_every_file():
    edges = guest_client.import_edges(PLAN)
    assert ("pkg/api.py", "pkg/core.py") in edges and ("pkg/core.py", "pkg/util.py") in edges
    assert ("pkg/io/reader.py", "pkg/util.py") in edges and ("pkg/io/reader.py", "pkg/io/writer.py") in edges
    assert ("pkg/api.py", "pkg/cli.py") in edges and ("pkg/api.py", "pkg/util.py") in edges
    own = guest_client.owners(PLAN, 4)
    assert set(own) == set(PLAN) and set(own.values()) == {1, 2, 3, 4}
    assert own == guest_client.owners(dict(reversed(list(PLAN.items()))), 4)


def test_combined_project_takes_each_file_from_its_owner_only(tmp_path):
    import subprocess
    import cpe_team
    base = tmp_path / "base"
    (base / "docs").mkdir(parents=True)
    (base / "docs/PRD.md").write_text("prd\n")

    def patch_of(changes):
        work = tmp_path / "w"
        if work.exists():
            __import__("shutil").rmtree(work)
        __import__("shutil").copytree(base, work)
        git = ["git", "-c", "user.name=t", "-c", "user.email=t@localhost", "-C", str(work)]
        for a in (["init", "-q"], ["add", "--all"], ["commit", "-qm", "b"]):
            subprocess.run([*git, *a], check=True, capture_output=True)
        for rel, text in changes.items():
            (work / rel).parent.mkdir(parents=True, exist_ok=True)
            (work / rel).write_text(text)
        subprocess.run([*git, "add", "--all"], check=True)
        return subprocess.run([*git, "diff", "--cached", "HEAD"], check=True, capture_output=True).stdout.decode()

    own = {"pkg/a.py": 1, "pkg/b.py": 2}
    patches = {1: patch_of({"pkg/a.py": "A by 1\n", "pkg/b.py": "B by 1 (discarded)\n", "notes.txt": "one\n"}),
               2: patch_of({"pkg/a.py": "A by 2 (discarded)\n", "pkg/b.py": "B by 2\n", "notes.txt": "two\n", "docs/PRD.md": "edited\n"})}
    made = cpe_team.combine(base, patches, own, tmp_path / "out")
    read = lambda rel: (tmp_path / "out" / rel).read_text()  # noqa: E731
    assert (read("pkg/a.py"), read("pkg/b.py"), read("notes.txt"), read("docs/PRD.md")) == ("A by 1\n", "B by 2\n", "one\n", "edited\n")
    assert made["does_not_apply"] == []
    text = cpe_team.diff(base, tmp_path / "out")
    assert "+A by 1" in text and "+B by 2" in text and "discarded" not in text


class TeamWorld:
    """Two agents in threads against one fake world: drafts (share, peek), messages, and a scripted model."""

    def __init__(self):
        import threading
        self.lock, self.drafts, self.revs, self.inputs, self.events, self.seq = threading.Lock(), {}, {}, [], [], 0
        self.calls, self.said, self.tools = {"agent-1": 0, "agent-2": 0}, [], {}

    def me(self):
        import threading
        return threading.current_thread().name

    def request(self, path, body=None):
        me = self.me()
        with self.lock:
            if path == "/world/view":
                shared = {a: {"rev": self.revs.get(a, 0), "chunks": len(self.drafts.get(a, []))} for a in ("agent-1", "agent-2")}
                return {"submissionLimits": {"maxPatchBytes": 262144, "chunkBytes": 2048, "maxChunks": 128}, "shared": shared}
            if path.startswith("/world/messages"):
                since = int(path.split("=")[1])
                return {"messages": [m for m in self.said if m["to"] == me and m["n"] > since]}
            if path == "/world/act":
                self.seq += 1
                if body["a"] == "share":
                    if body["index"] == 0:
                        self.drafts[me], self.revs[me] = [], self.revs.get(me, 0) + 1
                    if body["text"]:
                        self.drafts[me].append(body["text"])
                    self.inputs.append({"k": "act", "agent": me, "body": body, "seq": self.seq, "t": self.seq * 1000})
                    self.events.append({"kind": "task.shared", "seq": self.seq, "actor": me})
                    return {"ok": True}
                if body["a"] == "peek":
                    return {"ok": True, "text": self.drafts[body["agent"]][body["index"]]}
                if body["a"] == "say":
                    self.said.append({"n": self.seq, "to": body["to"], "from": me, "text": body["text"]})
                    return {"ok": True}
            assert path == "/v1/responses", path
            self.calls[me] += 1
            n = self.calls[me]
            self.tools[me] = [t["name"] for t in body.get("tools", [])]
            text = json.dumps(body["input"])
        bash = lambda c: {"type": "function_call", "call_id": f"{me}{n}", "name": "bash", "arguments": json.dumps({"command": c})}  # noqa: E731
        done = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "finished"}]}
        if me == "agent-1" and "Your files:" not in text:  # planning
            item = bash("mkdir -p pkg && printf 'from .b import g\\n\\ndef f():\\n    raise NotImplementedError\\n' > pkg/a.py && "
                        "printf 'def g():\\n    raise NotImplementedError\\n' > pkg/b.py && : > pkg/__init__.py") if n == 1 else done
        else:
            mine = text.split("Your files:\\n")[1].split("\\n\\nThe other")[0].split("\\n")
            step = n - (2 if me == "agent-1" else 0)
            if step == 1:
                item = bash(" && ".join(f"printf '# done by {me}\\n' >> {f}" for f in mine) + " && printf 'x' >> " + ("pkg/b.py" if "pkg/b.py" not in mine else "pkg/a.py"))
            elif step == 2:
                item = done
            elif step == 3:
                item = {"type": "function_call", "call_id": f"{me}{n}", "name": "sync_team", "arguments": "{}"}
            else:
                item = done
        return {"status": "completed", "output": [item], "usage": {"input_tokens": 90, "output_tokens": 10}}


def test_team_plans_then_owners_implement_and_the_combined_project_takes_owned_files(tmp_path, monkeypatch):
    import threading
    from types import SimpleNamespace
    import cpe_team
    import snapshots
    world = TeamWorld()
    source = tmp_path / "source"
    source.mkdir()
    (source / "README").write_text("baseline\n")
    real_sleep = guest_client.time.sleep
    monkeypatch.setattr(guest_client, "request", world.request)
    monkeypatch.setattr(guest_client, "submit", lambda text: None)
    monkeypatch.setattr(guest_client.time, "sleep", lambda s: real_sleep(0.01))
    errors = []

    def agent(name, peer):
        args = SimpleNamespace(max_actions=50, model="fixture", max_output_tokens=32, reasoning_effort="", api="responses",
                               agent=name, team=2, keep_tokens=800, snapshot_seconds=0, plan_seconds=900)
        task = {"description": "fixture task", "communication": True, "peer": peer, "peers": [peer]}
        try:
            guest_client.coding(args, task, work=tmp_path / name / "repo", source=source)
        except Exception as error:  # noqa: BLE001
            errors.append((name, repr(error)))

    threads = [threading.Thread(target=agent, args=a, name=a[0]) for a in (("agent-1", "agent-2"), ("agent-2", "agent-1"))]
    for t in threads:
        (tmp_path / t.name).mkdir()
        t.start()
    for t in threads:
        t.join(60)
    assert not errors and not any(t.is_alive() for t in threads)
    assert "sync_team" in world.tools["agent-2"] and "send_message" in world.tools["agent-2"]
    export = tmp_path / "export/tree/var/lib/openswarm/r0/witness"
    export.mkdir(parents=True)
    (export / "inputs.jsonl").write_text("".join(json.dumps(r) + "\n" for r in world.inputs))
    (export / "events.jsonl").write_text("".join(json.dumps(r) + "\n" for r in world.events))
    rows = snapshots.read(tmp_path / "export")
    assert rows["agent-1"][0]["reason"] == "plan" and all(r["complete"] for v in rows.values() for r in v)
    assert [r["reason"] for r in rows["agent-2"]][-1] == "end"
    plan = tmp_path / "plan"
    cpe_team.tree(source, rows["agent-1"][0]["patch"], plan)
    (source / "pkg").mkdir()
    (source / "pkg/shipped_data.py").write_text("ROWS = []\n")  # a .py file the starting workspace ships is nobody's
    (plan / "pkg/shipped_data.py").write_text("ROWS = []\n")
    own = guest_client.owners(guest_client.source_files(plan, source), 2)
    assert set(own) == {"pkg/__init__.py", "pkg/a.py", "pkg/b.py"} and set(own.values()) == {1, 2}
    made = cpe_team.combine(source, {1: rows["agent-1"][-1]["patch"], 2: rows["agent-2"][-1]["patch"]}, own, tmp_path / "out")
    assert made["does_not_apply"] == []
    for rel, k in own.items():
        text = (tmp_path / "out" / rel).read_text()
        assert f"# done by agent-{k}" in text and f"# done by agent-{3 - k}" not in text and not text.endswith("x")
    # after sync_team each workspace holds the other agent's file as its owner wrote it
    for k in (1, 2):
        for rel, o in own.items():
            if o != k:
                assert f"# done by agent-{o}" in (tmp_path / f"agent-{k}" / "repo" / rel).read_text()
